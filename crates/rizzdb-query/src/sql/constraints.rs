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

use super::row_expr::RowScope;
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
    table_name: &rizzdb_core::ObjectName,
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
                message: format!("table {:?} has too many columns", table_name.display_sql()),
            })?);
            if child_cols.contains(&cid) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                    message: format!("column {col_name:?} specified more than once in FOREIGN KEY"),
                });
            }
            child_cols.push(cid);
        }

        let is_self_ref = match &pfk.parent_table.schema {
            Some(ps) => ps == table_name.schema() && pfk.parent_table.name == table_name.name(),
            None => pfk.parent_table.name == table_name.name(),
        };
        let (parent_table, parent_cols, parent_types) = if is_self_ref {
            let pcols = match &pfk.parent_columns {
                None => {
                    if pk_ids.is_empty() {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "there is no primary key for referenced table {:?}",
                                table_name.display_sql()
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
                                message: format!(
                                    "table {:?} has too many columns",
                                    table_name.display_sql()
                                ),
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
                        table_name.display_sql()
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
                                parent_def.name.display_sql()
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
                        parent_def.name.display_sql()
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
                def.name.display_sql(),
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
                    other.name.display_sql(),
                    fk_display_name(&other, fk),
                ));
            }
        }
    }
    Ok(())
}

/// Rejects `DROP INDEX` when the dropped unique index is the sole unique backing for a live
/// foreign key.
pub(super) fn check_drop_index_fks(
    txn: &mut Txn<'_>,
    idx_id: IndexId,
    cascade: bool,
) -> Result<()> {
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
    let mut dependent_fks: Vec<(TableId, String)> = Vec::new();
    for t in &tables {
        for fk in &t.constraints.foreign_keys {
            if fk.parent_table == parent_def.id && sorted_cols(&fk.parent_columns) == target_sorted
            {
                if !cascade {
                    return Err(Error::foreign_key_violation(
                        t.name.display_sql(),
                        fk_display_name(t, fk),
                    ));
                }
                dependent_fks.push((t.id, t.effective_fk_name(fk)));
            }
        }
    }
    for (child_id, fk_name) in dependent_fks {
        txn.drop_foreign_key_constraint(child_id, &fk_name)?;
    }
    Ok(())
}

/// Evaluates persisted OID-bound `DEFAULT` and `CHECK` [`rizzdb_core::CatalogExpr`] IR for a
/// table across rows of `COPY FROM STDIN` and embedded Rust callers
/// (`docs/internals/mvcc-and-transactions.md`).
pub struct CompiledTableConstraints {
    has_defaults: bool,
    has_checks: bool,
    volatile_defaults: rizzdb_core::FxSet<ColumnId>,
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
    /// Prepares constraint metadata from `def`'s persisted [`rizzdb_core::CatalogExpr`] IR.
    pub fn compile(def: &TableDef) -> Result<Self> {
        let mut volatile_defaults = rizzdb_core::FxSet::new();
        let mut has_defaults = false;
        for (&cid, expr) in &def.constraints.default_exprs {
            if !def.is_dropped(cid) {
                has_defaults = true;
                if expr.has_volatile_or_catalog_func() {
                    volatile_defaults.insert(cid);
                }
            }
        }
        Ok(Self {
            has_defaults,
            has_checks: !def.constraints.checks.is_empty(),
            volatile_defaults,
        })
    }

    /// Prepares constraint metadata from `def`'s persisted [`rizzdb_core::CatalogExpr`] IR.
    pub fn compile_for_txn(_txn: &rizzdb_txn::Txn<'_>, def: &TableDef) -> Result<Self> {
        Self::compile(def)
    }

    /// Prepares constraint metadata from `def`'s persisted [`rizzdb_core::CatalogExpr`] IR.
    pub fn compile_with_catalog<C: rizzdb_sql::CatalogLookup>(
        _catalog: &C,
        def: &TableDef,
    ) -> Result<Self> {
        Self::compile(def)
    }

    /// Whether the table defines any `DEFAULT` expressions beyond column storage defaults.
    pub fn has_defaults(&self) -> bool {
        self.has_defaults
    }

    /// Whether the table defines any `CHECK` constraints.
    pub fn has_checks(&self) -> bool {
        self.has_checks
    }

    /// Whether column `cid`'s `DEFAULT` expression is volatile or calls a catalog/sequence
    /// function (such as `nextval(...)` or `gen_random_uuid()`), requiring per-row evaluation.
    pub fn is_volatile_default(&self, cid: ColumnId) -> bool {
        self.volatile_defaults.contains(&cid)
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
        let hook = |name: &str, args: &[Value]| catalog_funcs.and_then(|f| f(name, args));
        let cf =
            catalog_funcs.map(|_| &hook as rizzdb_exec::funcs::catalog_eval::CatalogFuncHook<'_>);
        rizzdb_exec::funcs::catalog_eval::eval_table_default(def, cid, res, cf, None)
    }

    /// Validates all table `CHECK` constraints against `row` using SQL three-valued logic
    /// (`TRUE` and `UNKNOWN`/`NULL` pass; `FALSE` fails with [`Error::CheckViolation`]).
    pub fn check_row(
        &self,
        def: &TableDef,
        row: &Row,
        res: &rizzdb_txn::SnapshotEvalResources,
    ) -> Result<()> {
        if !self.has_checks {
            return Ok(());
        }
        rizzdb_exec::funcs::catalog_eval::eval_table_checks(
            def,
            row.values(),
            res.as_resources(),
            None,
            None,
        )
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

/// Whether `expr` invokes any catalog/sequence function (or embeds a `SequenceRef`), meaning
/// DDL validation must check return-type compatibility without evaluating it (avoiding side
/// effects such as advancing sequences).
pub(super) fn catalog_expr_calls_catalog_func(expr: &rizzdb_core::CatalogExpr) -> bool {
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            rizzdb_core::CatalogExpr::SequenceRef(_) => return true,
            rizzdb_core::CatalogExpr::Column(_) | rizzdb_core::CatalogExpr::Literal(_) => {}
            rizzdb_core::CatalogExpr::Cast { expr: e, .. }
            | rizzdb_core::CatalogExpr::Neg(e)
            | rizzdb_core::CatalogExpr::Not(e)
            | rizzdb_core::CatalogExpr::IsNull(e)
            | rizzdb_core::CatalogExpr::InList { expr: e, .. } => stack.push(e),
            rizzdb_core::CatalogExpr::BinOp { lhs, rhs, .. }
            | rizzdb_core::CatalogExpr::Cmp { lhs, rhs, .. }
            | rizzdb_core::CatalogExpr::And(lhs, rhs)
            | rizzdb_core::CatalogExpr::Or(lhs, rhs)
            | rizzdb_core::CatalogExpr::Like {
                expr: lhs,
                pattern: rhs,
                ..
            } => {
                stack.push(lhs);
                stack.push(rhs);
            }
            rizzdb_core::CatalogExpr::Case {
                operand,
                branches,
                else_expr,
            } => {
                if let Some(op) = operand {
                    stack.push(op);
                }
                for (w, t) in branches {
                    stack.push(w);
                    stack.push(t);
                }
                if let Some(el) = else_expr {
                    stack.push(el);
                }
            }
            rizzdb_core::CatalogExpr::Func { op, args, .. } => {
                if op.is_catalog_func() {
                    return true;
                }
                stack.extend(args.iter());
            }
            rizzdb_core::CatalogExpr::RowCompare { lhs, rhs, .. } => {
                stack.extend(lhs.iter());
                stack.extend(rhs.iter());
            }
            rizzdb_core::CatalogExpr::RowInList { lhs, rows, .. } => {
                stack.extend(lhs.iter());
                for row in rows {
                    stack.extend(row.iter());
                }
            }
        }
    }
    false
}

pub(super) fn bind_and_validate_default_expr<C: rizzdb_sql::CatalogLookup>(
    catalog: &C,
    col: &ColumnDef,
    type_bound: Option<rizzdb_core::ColumnTypeBound>,
    expr_sql: &str,
    statement: &dyn rizzdb_core::ctx::Resources,
) -> Result<rizzdb_core::CatalogExpr> {
    let (expr, inferred) = rizzdb_sql::bind_default_expr(catalog, col, expr_sql)?;
    validate_bound_default_expr(&expr, inferred, col, type_bound, statement)?;
    Ok(expr)
}

pub(super) fn validate_bound_default_expr(
    expr: &rizzdb_core::CatalogExpr,
    inferred: Option<DataType>,
    col: &ColumnDef,
    type_bound: Option<rizzdb_core::ColumnTypeBound>,
    statement: &dyn rizzdb_core::ctx::Resources,
) -> Result<()> {
    if catalog_expr_calls_catalog_func(expr) {
        // Catalog functions (e.g. `nextval(...)`) are evaluated per row at INSERT/COPY time,
        // never during DDL, so check type compatibility against a representative value of the
        // expression's inferred return type without advancing sequences.
        let inferred = inferred.or_else(|| expr.static_data_type(&[]));
        if let Some(inferred) = inferred {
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
        if let Some(inferred) = inferred
            && !matches!(expr, rizzdb_core::CatalogExpr::Literal(Value::Null))
            && !matches!(expr, rizzdb_core::CatalogExpr::Literal(v) if col.data_type.admits(v))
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
        let ctx = rizzdb_exec::funcs::catalog_eval::CatalogEvalCtx::constant(statement);
        let sample = rizzdb_exec::funcs::catalog_eval::eval_catalog_expr(&ctx, expr)?
            .coerce_for_assignment_with_enums(col.data_type, statement.time_zone(), &|id| {
                statement.enum_def(id)
            })?;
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
    table_name: &rizzdb_core::ObjectName,
    columns: &[ColumnDef],
    default_exprs: &[(String, String)],
    prebound_defaults: &[(String, rizzdb_core::CatalogExpr)],
    checks: &[rizzdb_sql::ParsedCheckConstraint],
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
            message: format!("table {:?} has too many columns", table_name.display_sql()),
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
            message: format!("table {:?} has too many columns", table_name.display_sql()),
        })?);
        let bound_expr = bind_and_validate_default_expr(
            catalog,
            &columns[pos],
            bounds_map.get(&cid).copied(),
            expr_sql,
            statement,
        )?;
        map.insert(cid, bound_expr);
    }
    for (col_name, expr) in prebound_defaults {
        let pos = columns
            .iter()
            .position(|c| c.name == *col_name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: col_name.clone(),
            })?;
        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
            kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
            message: format!("table {:?} has too many columns", table_name.display_sql()),
        })?);
        validate_bound_default_expr(
            expr,
            expr.static_data_type(&[]),
            &columns[pos],
            bounds_map.get(&cid).copied(),
            statement,
        )?;
        map.insert(cid, expr.clone());
    }
    let mut validated_checks = Vec::with_capacity(checks.len());
    for chk in checks {
        let expr = rizzdb_sql::bind_check_expr(
            catalog,
            RowScope::Columns {
                table: table_name,
                columns,
            },
            &chk.expr_sql,
        )?;
        validated_checks.push(CheckConstraint {
            name: chk.name.clone(),
            expr,
            validated: chk.validated,
        });
    }
    Ok(TableConstraints {
        default_exprs: map,
        checks: validated_checks,
        foreign_keys,
        type_bounds: bounds_map,
        dropped_defaults: Default::default(),
    })
}

pub(super) fn validate_table_checks(def: &TableDef) -> Result<()> {
    for chk in &def.constraints.checks {
        chk.expr
            .validate_in_context(rizzdb_core::ExprContext::Check, Some(def))?;
    }
    Ok(())
}
