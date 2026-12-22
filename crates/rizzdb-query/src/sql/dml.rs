//! SQL DML execution (`INSERT`, `UPDATE`, `DELETE`, `ON CONFLICT`, `RETURNING`, constraints; `ADR-0061`, `ADR-0062`).

use super::row_expr::{LazyRowBinder, RowClause, RowEval, RowExpr, RowScope};
use super::*;

fn check_finite_float(v: Value) -> Result<Value> {
    Ok(v)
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
/// `INSERT`, `UPDATE`, or `COPY FROM STDIN` (ADR-0056).
pub struct CompiledTableConstraints {
    defaults: HashMap<ColumnId, (String, RowExpr)>,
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
        let mut defaults = HashMap::with_capacity(def.constraints.default_exprs.len());
        for (&cid, expr_sql) in &def.constraints.default_exprs {
            if !def.is_dropped(cid) {
                let bound = RowExpr::bind_sql(expr_sql, RowScope::Constant, DEFAULT_CLAUSE)?;
                defaults.insert(cid, (expr_sql.clone(), bound));
            }
        }
        let mut checks = Vec::with_capacity(def.constraints.checks.len());
        let binder = LazyRowBinder::new(RowScope::Table(def));
        for chk in &def.constraints.checks {
            let bound = binder.bind(&chk.expr, CHECK_CLAUSE)?;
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
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<Value> {
        self.eval_default_with(def, cid, res, None)
    }

    /// Evaluates the default value for column `cid` using `ctx` so sequence defaults
    /// (`nextval(...)`) advance cleanly per row during `COPY FROM STDIN`.
    pub fn eval_default_with_context(
        &self,
        def: &TableDef,
        cid: ColumnId,
        res: &dyn rizzdb_core::ctx::Resources,
        ctx: Option<&CatalogDefaultContext>,
    ) -> Result<Value> {
        self.eval_default_with(def, cid, res, ctx.map(|c| c.funcs.as_ref()))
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
                dt.parse_assignment_value(s)?
            } else {
                let raw = match catalog_funcs {
                    Some(cf) => expr.eval_constant_with_catalog(res, cf)?,
                    None => expr.eval_constant(res)?,
                };
                check_finite_float(raw)?.coerce_for_assignment(dt)?
            };
            if let Some(&bound) = def.constraints.type_bounds.get(&cid) {
                return bound.enforce_assignment(raw_val);
            }
            return Ok(raw_val);
        }
        let stored = def.default_of(cid).clone();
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
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<()> {
        if self.checks.is_empty() {
            return Ok(());
        }
        for (name, expr) in &self.checks {
            let val = expr.eval_row(res, def, row, None)?;
            match val {
                Value::Bool(true) | Value::Null => {}
                Value::Bool(false) => {
                    return Err(Error::CheckViolation {
                        table: def.name.clone(),
                        constraint: name
                            .clone()
                            .unwrap_or_else(|| format!("{}_check", def.name)),
                    });
                }
                other => {
                    return Err(Error::InvalidQuery {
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
        res: &dyn rizzdb_core::ctx::Resources,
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
            fk::check_row_foreign_keys(txn, def, &row)?;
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
                fk::check_row_foreign_keys(txn, def, &row)?;
            }
        }
        Ok(())
    }
}

pub(super) fn build_table_constraints(
    table_name: &str,
    columns: &[ColumnDef],
    default_exprs: &[(String, String)],
    checks: &[CheckConstraint],
    foreign_keys: Vec<ForeignKeyConstraint>,
    type_bounds: &[(String, rizzdb_core::ColumnTypeBound)],
) -> Result<TableConstraints> {
    let statement = crate::Statement::new();
    let mut bounds_map = BTreeMap::new();
    for (col_name, bound) in type_bounds {
        let pos = columns
            .iter()
            .position(|c| c.name == *col_name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: col_name.clone(),
            })?;
        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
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
            message: format!("table {table_name:?} has too many columns"),
        })?);
        let col = &columns[pos];
        let bound = RowExpr::bind_sql(expr_sql, RowScope::Constant, DEFAULT_CLAUSE)?;
        let calls_catalog =
            rizzdb_exec::expr_calls_any(&bound.expr, &rizzdb_exec::funcs::CATALOG_FUNCTIONS);
        if calls_catalog {
            // Catalog functions (e.g. `nextval(...)`) are evaluated per row at INSERT/COPY time,
            // never during `CREATE TABLE`, so check type compatibility against a representative
            // value of the expression's inferred return type without advancing sequences.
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
                let coerced = sample.coerce_for_assignment(col.data_type)?;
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
                col.data_type.parse_assignment_value(s)?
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
                check_finite_float(bound.eval_constant(&statement)?)?
                    .coerce_for_assignment(col.data_type)?
            };
            if sample != Value::Null && !col.data_type.admits(&sample) {
                return Err(Error::InvalidValue {
                    message: format!(
                        "DEFAULT expression for column {:?} produced value incompatible with {:?}",
                        col.name, col.data_type
                    ),
                });
            }
            if let Some(&bound) = bounds_map.get(&cid) {
                let _ = bound.enforce_assignment(sample)?;
            }
        }
        map.insert(cid, expr_sql.clone());
    }
    let mut validated_checks = Vec::with_capacity(checks.len());
    for chk in checks {
        RowExpr::bind_sql(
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

pub(super) fn validate_table_checks(def: &TableDef) -> Result<()> {
    if def.constraints.checks.is_empty() {
        return Ok(());
    }
    let binder = LazyRowBinder::new(RowScope::Table(def));
    for chk in &def.constraints.checks {
        binder.bind(&chk.expr, CHECK_CLAUSE)?;
    }
    Ok(())
}
