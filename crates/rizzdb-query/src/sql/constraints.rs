//! Table constraint DDL validation, DDL dependency guards, and compiled `DEFAULT`/`CHECK`/FK
//! row validation helpers shared by SQL DDL, `COPY FROM STDIN`, and embedded Rust callers
//! (`docs/internals/mvcc-and-transactions.md`).
//!
//! Runtime SQL DML execution and row-level foreign-key enforcement live in `rizzdb-exec`
//! (`rizzdb_exec::check_row_foreign_keys`, `rizzdb_exec::fk_display_name`).

use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnId, DataType, Error, ForeignKeyConstraint, IndexId, Result,
    Row, TableConstraints, TableDef, TableId, Value,
};
use rizzdb_exec::{check_row_foreign_keys, fk_display_name};
use rizzdb_sql::utility::ParsedForeignKey;
use rizzdb_txn::Txn;

use super::row_expr::{LazyRowBinder, RowClause, RowEval, RowExpr, RowScope};
use super::*;

fn sorted_cols(cols: &[ColumnId]) -> Vec<ColumnId> {
    let mut out = cols.to_vec();
    out.sort();
    out
}

/// Validates and resolves all `FOREIGN KEY` clauses of a `CREATE TABLE` statement against the
/// transaction's effective catalog (or the new table itself for self-referencing constraints).
pub(super) fn resolve_create_table_fks(
    ro: &Txn<'_>,
    table_name: &str,
    columns: &[ColumnDef],
    pk_ids: &[ColumnId],
    resolved_uniques: &[(String, Vec<ColumnId>)],
    parsed_fks: &[ParsedForeignKey],
) -> Result<Vec<ForeignKeyConstraint>> {
    if parsed_fks.is_empty() {
        return Ok(Vec::new());
    }
    let pk_sorted = sorted_cols(pk_ids);
    let mut out = Vec::with_capacity(parsed_fks.len());

    for pfk in parsed_fks {
        if pfk.columns.is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "FOREIGN KEY must reference at least one child column".to_owned(),
            });
        }
        let mut child_cols = Vec::with_capacity(pfk.columns.len());
        for col_name in &pfk.columns {
            let pos = columns
                .iter()
                .position(|c| c.name == *col_name)
                .ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
            let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                message: format!("table {table_name:?} has too many columns"),
            })?);
            if child_cols.contains(&cid) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                    message: format!("column {col_name:?} specified more than once in FOREIGN KEY"),
                });
            }
            child_cols.push(cid);
        }

        let (tbl_sch, _) = rizzdb_core::split_schema_name(table_name);
        let parent_canonical_if_same_schema = if pfk.parent_table.contains('.') {
            let (ps, pb) = rizzdb_core::split_schema_name(&pfk.parent_table);
            rizzdb_core::make_schema_key(ps, pb)
        } else {
            rizzdb_core::make_schema_key(tbl_sch, &pfk.parent_table)
        };
        let is_self_ref = pfk.parent_table.eq_ignore_ascii_case(table_name)
            || parent_canonical_if_same_schema.eq_ignore_ascii_case(table_name);
        let (parent_table, parent_cols, parent_types) = if is_self_ref {
            let pcols = match &pfk.parent_columns {
                None => {
                    if pk_ids.is_empty() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "there is no primary key for referenced table {table_name:?}"
                            ),
                        });
                    }
                    pk_ids.to_vec()
                }
                Some(names) => {
                    if names.is_empty() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: "FOREIGN KEY REFERENCES column list cannot be empty"
                                .to_owned(),
                        });
                    }
                    let mut ids = Vec::with_capacity(names.len());
                    for pname in names {
                        let pos =
                            columns
                                .iter()
                                .position(|c| c.name == *pname)
                                .ok_or_else(|| Error::UnknownColumnName {
                                    name: pname.clone(),
                                })?;
                        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| {
                            Error::InvalidSchema {
                                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                                message: format!("table {table_name:?} has too many columns"),
                            }
                        })?);
                        if ids.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                                message: format!(
                                    "referenced column {pname:?} specified more than once in FOREIGN KEY"
                                ),
                            });
                        }
                        ids.push(cid);
                    }
                    ids
                }
            };
            let p_sorted = sorted_cols(&pcols);
            let matches_unique = (!pk_sorted.is_empty() && p_sorted == pk_sorted)
                || resolved_uniques
                    .iter()
                    .any(|(_, ucols)| sorted_cols(ucols) == p_sorted);
            if !matches_unique {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "there is no unique constraint matching given keys for referenced table {:?}",
                        table_name
                    ),
                });
            }
            let ptypes = pcols
                .iter()
                .map(|cid| columns[cid.index()].data_type)
                .collect::<Vec<_>>();
            (ForeignKeyConstraint::SELF_TABLE_SENTINEL, pcols, ptypes)
        } else {
            let parent_tid = super::ddl::resolve_table(ro, &pfk.parent_table)?;
            let parent_def = ro.table_def(parent_tid)?;
            let pcols = match &pfk.parent_columns {
                None => {
                    if !parent_def.has_primary_key() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "there is no primary key for referenced table {:?}",
                                parent_def.name
                            ),
                        });
                    }
                    parent_def.primary_key.clone()
                }
                Some(names) => {
                    if names.is_empty() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: "FOREIGN KEY REFERENCES column list cannot be empty"
                                .to_owned(),
                        });
                    }
                    let mut ids = Vec::with_capacity(names.len());
                    for pname in names {
                        let cid = live_col_ci(&parent_def, pname).ok_or_else(|| {
                            Error::UnknownColumnName {
                                name: pname.clone(),
                            }
                        })?;
                        if ids.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                                message: format!(
                                    "referenced column {pname:?} specified more than once in FOREIGN KEY"
                                ),
                            });
                        }
                        ids.push(cid);
                    }
                    ids
                }
            };
            let p_sorted = sorted_cols(&pcols);
            let parent_pk_sorted = sorted_cols(&parent_def.primary_key);
            let matches_unique = (!parent_pk_sorted.is_empty() && p_sorted == parent_pk_sorted)
                || ro.ready_unique_indexes_of(parent_tid).iter().any(|ix| {
                    ix.is_constraint_eligible_unique()
                        && ix
                            .plain_full_ordered_columns()
                            .is_some_and(|cols| sorted_cols(&cols) == p_sorted)
                });
            if !matches_unique {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "there is no unique constraint matching given keys for referenced table {:?}",
                        parent_def.name
                    ),
                });
            }
            let ptypes = pcols
                .iter()
                .map(|cid| parent_def.columns[cid.index()].data_type)
                .collect::<Vec<_>>();
            (parent_tid, pcols, ptypes)
        };

        if child_cols.len() != parent_cols.len() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "FOREIGN KEY column count ({}) does not match referenced column count ({})",
                    child_cols.len(),
                    parent_cols.len()
                ),
            });
        }
        for (&ccid, &ptype) in child_cols.iter().zip(&parent_types) {
            let ctype = columns[ccid.index()].data_type;
            if ctype != ptype && !(ctype.is_integer() && ptype.is_integer()) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "FOREIGN KEY column {:?} type {:?} does not match referenced column type {:?}",
                        columns[ccid.index()].name,
                        ctype,
                        ptype
                    ),
                });
            }
        }

        out.push(ForeignKeyConstraint {
            name: pfk.name.clone(),
            columns: child_cols,
            parent_table,
            parent_columns: parent_cols,
            on_delete: pfk.on_delete,
            on_update: pfk.on_update,
            validated: true,
        });
    }
    Ok(out)
}

/// Rejects `ALTER TABLE ... DROP COLUMN` when any live foreign key (own or external) depends on
/// `(table_id, cid)`.
pub(super) fn check_drop_column_fks(
    txn: &Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    cid: ColumnId,
) -> Result<()> {
    for fk in &def.constraints.foreign_keys {
        if fk.columns.contains(&cid)
            || (fk.parent_table == table_id && fk.parent_columns.contains(&cid))
        {
            return Err(Error::foreign_key_violation(
                def.name.clone(),
                fk_display_name(def, fk),
            ));
        }
    }
    for other in txn.live_tables() {
        if other.id == table_id {
            continue;
        }
        for fk in &other.constraints.foreign_keys {
            if fk.parent_table == table_id && fk.parent_columns.contains(&cid) {
                return Err(Error::foreign_key_violation(
                    other.name.clone(),
                    fk_display_name(&other, fk),
                ));
            }
        }
    }
    Ok(())
}

/// Rejects `DROP INDEX` when the dropped unique index is the sole unique backing for a live
/// foreign key.
pub(super) fn check_drop_index_fks(txn: &Txn<'_>, idx_id: IndexId) -> Result<()> {
    let tables = txn.live_tables();
    let mut found = None;
    for t in &tables {
        for ix in txn.indexes_of(t.id) {
            if ix.id == idx_id {
                found = Some((t.clone(), ix));
                break;
            }
        }
        if found.is_some() {
            break;
        }
    }
    let Some((parent_def, idx)) = found else {
        return Ok(());
    };
    if !idx.is_constraint_eligible_unique() {
        return Ok(());
    }
    let Some(idx_cols) = idx.plain_full_ordered_columns() else {
        return Ok(());
    };
    let target_sorted = sorted_cols(&idx_cols);
    if parent_def.has_primary_key() && sorted_cols(&parent_def.primary_key) == target_sorted {
        return Ok(());
    }
    let other_unique_exists = txn
        .ready_unique_indexes_of(parent_def.id)
        .iter()
        .any(|other| {
            other.id != idx_id
                && other.is_constraint_eligible_unique()
                && other
                    .plain_full_ordered_columns()
                    .is_some_and(|cols| sorted_cols(&cols) == target_sorted)
        });
    if other_unique_exists {
        return Ok(());
    }
    for t in &tables {
        for fk in &t.constraints.foreign_keys {
            if fk.parent_table == parent_def.id && sorted_cols(&fk.parent_columns) == target_sorted
            {
                return Err(Error::foreign_key_violation(
                    t.name.clone(),
                    fk_display_name(t, fk),
                ));
            }
        }
    }
    Ok(())
}

const DEFAULT_CLAUSE: RowClause<'static> = RowClause {
    place: "in DEFAULT expression",
    params: false,
    subqueries: false,
};
const CHECK_CLAUSE: RowClause<'static> = RowClause {
    place: "in CHECK constraint",
    params: false,
    subqueries: false,
};

/// Pre-parsed `DEFAULT` and `CHECK` expressions for a table, reused across every row of an
/// `INSERT`, `UPDATE`, or `COPY FROM STDIN` (docs/internals/mvcc-and-transactions.md).
pub struct CompiledTableConstraints {
    defaults: FxMap<ColumnId, (String, RowExpr)>,
    checks: Vec<(Option<String>, RowExpr)>,
}

/// Snapshot-bound catalog-function context for evaluating `DEFAULT nextval(...)` per row
/// during `COPY FROM STDIN` without holding a borrow on the transaction.
pub struct CatalogDefaultContext {
    funcs: std::sync::Arc<rizzdb_exec::ctx::CatalogFuncs>,
}

impl CatalogDefaultContext {
    /// Captures a sequence-capable catalog snapshot from `txn`.
    pub fn from_txn(txn: &Txn<'_>) -> Self {
        let snap = pg_catalog::CatalogFnSnapshot::of(txn);
        Self {
            funcs: super::catalog_funcs::snapshot_funcs(snap),
        }
    }
}

impl CompiledTableConstraints {
    /// Parses the catalog-stored `DEFAULT` and `CHECK` SQL expressions of `def`.
    pub fn compile(def: &TableDef) -> Result<Self> {
        Self::compile_with_catalog(&rizzdb_sql::ir::EmptyCatalog, def)
    }

    /// Parses the catalog-stored `DEFAULT` and `CHECK` SQL expressions of `def` against `txn`'s
    /// live catalog snapshot so user-defined `ENUM` casts and built-in enum functions bind cleanly
    /// (`docs/internals/sql-and-types.md`).
    pub fn compile_for_txn(txn: &rizzdb_txn::Txn<'_>, def: &TableDef) -> Result<Self> {
        let cat = crate::reader::ReaderCatalog(txn);
        Self::compile_with_catalog(&cat, def)
    }

    /// Parses the catalog-stored `DEFAULT` and `CHECK` SQL expressions of `def` using `catalog`
    /// so user-defined `ENUM` casts and built-in enum functions bind cleanly (`docs/internals/sql-and-types.md`).
    pub fn compile_with_catalog<C: rizzdb_sql::CatalogLookup>(
        catalog: &C,
        def: &TableDef,
    ) -> Result<Self> {
        let mut defaults = FxMap::with_capacity(def.constraints.default_exprs.len());
        for (&cid, expr_sql) in &def.constraints.default_exprs {
            if !def.is_dropped(cid) {
                let bound = RowExpr::bind_sql_with_catalog(
                    catalog,
                    expr_sql,
                    RowScope::Constant,
                    DEFAULT_CLAUSE,
                )?;
                defaults.insert(cid, (expr_sql.clone(), bound));
            }
        }
        let mut checks = Vec::with_capacity(def.constraints.checks.len());
        let binder = LazyRowBinder::new(RowScope::Table(def));
        for chk in &def.constraints.checks {
            let bound = binder.bind_with_catalog(catalog, &chk.expr, CHECK_CLAUSE)?;
            checks.push((chk.name.clone(), bound));
        }
        Ok(Self { defaults, checks })
    }

    /// Whether the table defines any `DEFAULT` expressions beyond column storage defaults.
    pub fn has_defaults(&self) -> bool {
        !self.defaults.is_empty()
    }

    /// Whether the table defines any `CHECK` constraints.
    pub fn has_checks(&self) -> bool {
        !self.checks.is_empty()
    }

    /// Whether column `cid`'s `DEFAULT` expression is volatile or calls a catalog/sequence
    /// function (such as `nextval(...)` or `gen_random_uuid()`), requiring per-row evaluation.
    pub fn is_volatile_default(&self, cid: ColumnId) -> bool {
        self.defaults
            .get(&cid)
            .is_some_and(|(_, expr)| expr_is_volatile_default(&expr.expr))
    }

    /// Evaluates the default value for column `cid` (or `Value::Null` for dropped columns).
    pub fn eval_default(
        &self,
        def: &TableDef,
        cid: ColumnId,
        res: &rizzdb_txn::SnapshotEvalResources,
    ) -> Result<Value> {
        self.eval_default_with(def, cid, res.as_resources(), None)
    }

    /// Evaluates the default value for column `cid` using `ctx` so sequence defaults
    /// (`nextval(...)`) advance cleanly per row during `COPY FROM STDIN`.
    pub fn eval_default_with_context(
        &self,
        def: &TableDef,
        cid: ColumnId,
        res: &rizzdb_txn::SnapshotEvalResources,
        ctx: Option<&CatalogDefaultContext>,
    ) -> Result<Value> {
        self.eval_default_with(def, cid, res.as_resources(), ctx.map(|c| c.funcs.as_ref()))
    }

    fn eval_default_with(
        &self,
        def: &TableDef,
        cid: ColumnId,
        res: &dyn rizzdb_core::ctx::Resources,
        catalog_funcs: Option<&rizzdb_exec::ctx::CatalogFuncs>,
    ) -> Result<Value> {
        if def.is_dropped(cid) {
            return Ok(Value::Null);
        }
        if let Some((raw_sql, expr)) = self.defaults.get(&cid) {
            let dt = def.columns[cid.index()].data_type;
            let raw_val = if let Ok(Some(v)) = dt.parse_decimal_literal(raw_sql.trim()) {
                v
            } else if let rizzdb_sql::TypedExpr::Literal(Value::Text(s), _) = &expr.expr
                && dt != rizzdb_core::DataType::Text
            {
                super::enums::parse_text_for_assignment(dt, s, res)?
            } else {
                let raw = match catalog_funcs {
                    Some(cf) => expr.eval_constant_with_catalog(res, cf)?,
                    None => expr.eval_constant(res)?,
                };
                raw.coerce_for_assignment_with_enums(dt, res.time_zone(), &|id| res.enum_def(id))?
            };
            if let Some(&bound) = def.constraints.type_bounds.get(&cid) {
                return bound.enforce_assignment(raw_val);
            }
            return Ok(raw_val);
        }
        let stored = def.insert_default_fallback(cid).clone();
        if let Some(&bound) = def.constraints.type_bounds.get(&cid) {
            return bound.enforce_assignment(stored);
        }
        Ok(stored)
    }

    /// Validates all table `CHECK` constraints against `row` using SQL three-valued logic
    /// (`TRUE` and `UNKNOWN`/`NULL` pass; `FALSE` fails with [`Error::CheckViolation`]).
    pub fn check_row(
        &self,
        def: &TableDef,
        row: &Row,
        res: &rizzdb_txn::SnapshotEvalResources,
    ) -> Result<()> {
        if self.checks.is_empty() {
            return Ok(());
        }
        let rc = res.as_resources();
        for (name, expr) in &self.checks {
            let val = expr.eval_row(rc, def, row, None)?;
            match val {
                Value::Bool(true) | Value::Null => {}
                Value::Bool(false) => {
                    return Err(Error::check_violation(
                        def.name.clone(),
                        name.clone()
                            .unwrap_or_else(|| format!("{}_check", def.name)),
                    ));
                }
                other => {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                        message: format!(
                            "CHECK constraint must evaluate to boolean, found {:?}",
                            expr_eval::value_data_type(&other)
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Enforces column type bounds (`SMALLINT`/`INT`/`VARCHAR`/`CHAR`), `NOT NULL` and column-type
    /// invariants (`TableDef::check_row`), and table `CHECK` constraints in one shared step used
    /// by both SQL `INSERT` and `COPY FROM STDIN`.
    pub fn finalize_insert_row(
        &self,
        def: &TableDef,
        mut values: Vec<Value>,
        res: &rizzdb_txn::SnapshotEvalResources,
    ) -> Result<Row> {
        def.apply_type_bounds(&mut values)?;
        let row = Row::new(values);
        def.check_row(&row)?;
        self.check_row(def, &row, res)?;
        Ok(row)
    }
}

/// Shared foreign-key validator for multi-row `INSERT` and `COPY FROM STDIN` statements.
///
/// Enforces foreign-key constraints without cloning full rows: external foreign keys are checked
/// immediately when no self-reference exists, while self-referential (or statement-deferred) rows
/// record only their 8-byte [`rizzdb_core::RowId`] under optional [`crate::QueryMemoryPool`]
/// metering and verify every written row once the statement finishes.
pub struct InsertFkValidator {
    has_fks: bool,
    has_self_ref_fk: bool,
    deferred_row_ids: Vec<rizzdb_core::RowId>,
    pending_bytes: usize,
    reservations: Vec<crate::MemoryReservation>,
}

impl InsertFkValidator {
    /// Creates an [`InsertFkValidator`] configured from `def`'s foreign-key metadata.
    #[must_use]
    pub fn new(def: &TableDef) -> Self {
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let has_self_ref_fk = def
            .constraints
            .foreign_keys
            .iter()
            .any(|fk| fk.parent_table == def.id);
        Self {
            has_fks,
            has_self_ref_fk,
            deferred_row_ids: Vec::new(),
            pending_bytes: 0,
            reservations: Vec::new(),
        }
    }

    /// Whether the target table defines any outgoing foreign-key constraints.
    #[inline]
    #[must_use]
    pub fn has_fks(&self) -> bool {
        self.has_fks
    }

    /// Records `row_id` for end-of-statement foreign-key verification, metering buffered IDs
    /// against `pool` (when supplied explicitly) or the statement of `txn` otherwise.
    pub fn defer_row_id(
        &mut self,
        row_id: rizzdb_core::RowId,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
        txn: &Txn<'_>,
    ) -> Result<()> {
        if !self.has_fks {
            return Ok(());
        }
        let step = std::mem::size_of::<rizzdb_core::RowId>();
        if let Some(pool) = pool {
            self.pending_bytes = self.pending_bytes.saturating_add(step);
            if self.pending_bytes >= 64 * 1024 {
                self.reservations.push(pool.reserve(self.pending_bytes)?);
                self.pending_bytes = 0;
            }
        } else {
            txn.statement().get().reserve(step)?;
        }
        self.deferred_row_ids.push(row_id);
        Ok(())
    }

    /// Inserts a validated `row` into `table_id`, checking external foreign keys immediately when
    /// no self-reference exists or deferring `RowId` verification for self-referential tables.
    pub fn insert_and_check(
        &mut self,
        txn: &mut Txn<'_>,
        table_id: rizzdb_core::TableId,
        def: &TableDef,
        row: Row,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
    ) -> Result<rizzdb_core::RowId> {
        if self.has_fks && !self.has_self_ref_fk {
            check_row_foreign_keys(txn, def, &row)?;
        }
        let rid = txn.insert(table_id, row)?;
        if self.has_self_ref_fk {
            self.defer_row_id(rid, pool, txn)?;
        }
        Ok(rid)
    }

    /// Completes all deferred foreign-key checks for `table_id` and releases buffered ID memory.
    pub fn finish(
        mut self,
        txn: &mut Txn<'_>,
        table_id: rizzdb_core::TableId,
        def: &TableDef,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
    ) -> Result<()> {
        if let Some(pool) = pool
            && self.pending_bytes > 0
        {
            self.reservations.push(pool.reserve(self.pending_bytes)?);
            self.pending_bytes = 0;
        }
        let statement = txn.statement();
        for rid in self.deferred_row_ids {
            statement.check_cancel()?;
            if let Some(row) = txn.get(table_id, rid)? {
                check_row_foreign_keys(txn, def, &row)?;
            }
        }
        Ok(())
    }
}

pub(super) fn validate_default_expr<C: rizzdb_sql::CatalogLookup>(
    catalog: &C,
    col: &ColumnDef,
    type_bound: Option<rizzdb_core::ColumnTypeBound>,
    expr_sql: &str,
    statement: &dyn rizzdb_core::ctx::Resources,
) -> Result<()> {
    let bound =
        RowExpr::bind_sql_with_catalog(catalog, expr_sql, RowScope::Constant, DEFAULT_CLAUSE)?;
    let calls_catalog =
        rizzdb_exec::expr_calls_any(&bound.expr, &rizzdb_exec::funcs::CATALOG_FUNCTIONS);
    if calls_catalog {
        // Catalog functions (e.g. `nextval(...)`) are evaluated per row at INSERT/COPY time,
        // never during DDL, so check type compatibility against a representative value of the
        // expression's inferred return type without advancing sequences.
        if let Some(inferred) = bound.expr.data_type() {
            if !DataType::can_coerce(
                inferred,
                col.data_type,
                rizzdb_core::CoercionContext::Assignment,
            ) {
                return Err(Error::InvalidValue {
                    message: format!(
                        "DEFAULT expression for column {:?} produced value incompatible with {:?}",
                        col.name, col.data_type
                    ),
                });
            }
            let sample = inferred.sample_value();
            let coerced = sample.coerce_for_assignment_with_enums(
                col.data_type,
                statement.time_zone(),
                &|id| statement.enum_def(id),
            )?;
            if coerced != Value::Null && !col.data_type.admits(&coerced) {
                return Err(Error::InvalidValue {
                    message: format!(
                        "DEFAULT expression for column {:?} produced value incompatible with {:?}",
                        col.name, col.data_type
                    ),
                });
            }
        }
    } else {
        let sample = if let Ok(Some(v)) = col.data_type.parse_decimal_literal(expr_sql.trim()) {
            v
        } else if let rizzdb_sql::TypedExpr::Literal(Value::Text(s), _) = &bound.expr
            && col.data_type != rizzdb_core::DataType::Text
        {
            super::enums::parse_text_for_assignment(col.data_type, s, statement)?
        } else {
            if let Some(inferred) = bound.expr.data_type()
                && !matches!(bound.expr, rizzdb_sql::TypedExpr::Literal(Value::Null, _))
                && !DataType::can_coerce(
                    inferred,
                    col.data_type,
                    rizzdb_core::CoercionContext::Assignment,
                )
            {
                return Err(Error::InvalidValue {
                    message: format!(
                        "DEFAULT expression for column {:?} has type {:?}, incompatible with {:?}",
                        col.name, inferred, col.data_type
                    ),
                });
            }
            bound
                .eval_constant(statement)?
                .coerce_for_assignment_with_enums(col.data_type, statement.time_zone(), &|id| {
                    statement.enum_def(id)
                })?
        };
        if sample != Value::Null && !col.data_type.admits(&sample) {
            return Err(Error::InvalidValue {
                message: format!(
                    "DEFAULT expression for column {:?} produced value incompatible with {:?}",
                    col.name, col.data_type
                ),
            });
        }
        if let Some(tb) = type_bound {
            let _ = tb.enforce_assignment(sample)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_table_constraints<C: rizzdb_sql::CatalogLookup>(
    catalog: &C,
    table_name: &str,
    columns: &[ColumnDef],
    default_exprs: &[(String, String)],
    checks: &[CheckConstraint],
    foreign_keys: Vec<ForeignKeyConstraint>,
    type_bounds: &[(String, rizzdb_core::ColumnTypeBound)],
    statement: &dyn rizzdb_core::ctx::Resources,
) -> Result<TableConstraints> {
    let mut bounds_map = BTreeMap::new();
    for (col_name, bound) in type_bounds {
        let pos = columns
            .iter()
            .position(|c| c.name == *col_name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: col_name.clone(),
            })?;
        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
            message: format!("table {table_name:?} has too many columns"),
        })?);
        bounds_map.insert(cid, *bound);
    }
    let mut map = BTreeMap::new();
    for (col_name, expr_sql) in default_exprs {
        let pos = columns
            .iter()
            .position(|c| c.name == *col_name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: col_name.clone(),
            })?;
        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
            message: format!("table {table_name:?} has too many columns"),
        })?);
        validate_default_expr(
            catalog,
            &columns[pos],
            bounds_map.get(&cid).copied(),
            expr_sql,
            statement,
        )?;
        map.insert(cid, expr_sql.clone());
    }
    let mut validated_checks = Vec::with_capacity(checks.len());
    for chk in checks {
        RowExpr::bind_sql_with_catalog(
            catalog,
            &chk.expr,
            RowScope::Columns {
                table: table_name,
                columns,
            },
            CHECK_CLAUSE,
        )?;
        validated_checks.push(chk.clone());
    }
    Ok(TableConstraints {
        default_exprs: map,
        checks: validated_checks,
        foreign_keys,
        type_bounds: bounds_map,
        dropped_defaults: Default::default(),
    })
}

fn expr_is_volatile_default(expr: &rizzdb_sql::TypedExpr) -> bool {
    const VOLATILE_DEFAULTS: [&str; 6] = [
        "NEXTVAL",
        "CURRVAL",
        "SETVAL",
        "LASTVAL",
        "GEN_RANDOM_UUID",
        "RANDOM",
    ];
    rizzdb_exec::expr_calls_any(expr, &VOLATILE_DEFAULTS)
        || rizzdb_exec::expr_calls_any(expr, &rizzdb_exec::funcs::CATALOG_FUNCTIONS)
}

pub(super) fn validate_table_checks<C: rizzdb_sql::CatalogLookup>(
    catalog: &C,
    def: &TableDef,
) -> Result<()> {
    if def.constraints.checks.is_empty() {
        return Ok(());
    }
    let binder = LazyRowBinder::new(RowScope::Table(def));
    for chk in &def.constraints.checks {
        binder.bind_with_catalog(catalog, &chk.expr, CHECK_CLAUSE)?;
    }
    Ok(())
}
