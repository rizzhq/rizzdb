//! SQL DML execution (`INSERT`, `UPDATE`, `DELETE`, `ON CONFLICT`, `RETURNING`, constraints; `ADR-0061`, `ADR-0062`).

use super::row_expr::{LazyRowBinder, RowClause, RowEval, RowExpr, RowScope};
use super::*;

fn parse_finite_float_text(text: &str) -> Result<Value> {
    let f: f64 = text.parse().map_err(|_| Error::InvalidValue {
        message: format!("invalid float literal {text:?}"),
    })?;
    if !f.is_finite() {
        return Err(Error::InvalidValue {
            message: format!("float literal {text:?} is not finite"),
        });
    }
    Ok(Value::float(f))
}

fn check_finite_float(v: Value) -> Result<Value> {
    Ok(v)
}

pub(super) fn resolve_arg(arg: &SqlArg, params: &[Value]) -> Result<Value> {
    match arg {
        SqlArg::Literal(v) => check_finite_float(v.clone()),
        SqlArg::DecimalText(s) => parse_finite_float_text(s),
        SqlArg::Param(idx) => {
            let v = params
                .get(*idx - 1)
                .cloned()
                .ok_or_else(|| Error::InvalidQuery {
                    message: format!("missing parameter ${idx}"),
                })?;
            check_finite_float(v)
        }
    }
}

const DEFAULT_CLAUSE: RowClause<'static> = RowClause {
    place: "in DEFAULT expression",
    params: false,
};
const VALUES_CLAUSE: RowClause<'static> = RowClause {
    place: "in VALUES expression",
    params: true,
};
const CHECK_CLAUSE: RowClause<'static> = RowClause {
    place: "in CHECK constraint",
    params: false,
};

/// A clause without parameters (they are substituted before binding).
const fn row_clause(place: &str) -> RowClause<'_> {
    RowClause {
        place,
        params: false,
    }
}

/// Pre-parsed `DEFAULT` and `CHECK` expressions for a table, reused across every row of an
/// `INSERT`, `UPDATE`, or `COPY FROM STDIN` (ADR-0056).
pub struct CompiledTableConstraints {
    defaults: HashMap<ColumnId, (String, RowExpr)>,
    checks: Vec<(Option<String>, RowExpr)>,
}

impl CompiledTableConstraints {
    /// Parses the catalog-stored `DEFAULT` and `CHECK` SQL expressions of `def`.
    pub fn compile(def: &TableDef) -> Result<Self> {
        let mut defaults = HashMap::with_capacity(def.constraints.default_exprs.len());
        for (&cid, expr_sql) in &def.constraints.default_exprs {
            if !def.is_dropped(cid) {
                let bound = RowExpr::bind(
                    &parse_sql_expr(expr_sql)?,
                    RowScope::Constant,
                    DEFAULT_CLAUSE,
                )?;
                defaults.insert(cid, (expr_sql.clone(), bound));
            }
        }
        let mut checks = Vec::with_capacity(def.constraints.checks.len());
        let binder = LazyRowBinder::new(RowScope::Table(def));
        for chk in &def.constraints.checks {
            let bound = binder.bind(&parse_sql_expr(&chk.expr)?, CHECK_CLAUSE)?;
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

    /// Evaluates the default value for column `cid` (or `Value::Null` for dropped columns).
    pub fn eval_default(&self, def: &TableDef, cid: ColumnId) -> Result<Value> {
        if def.is_dropped(cid) {
            return Ok(Value::Null);
        }
        if let Some((raw_sql, expr)) = self.defaults.get(&cid) {
            let dt = def.columns[cid.index()].data_type;
            let raw_val = if let Ok(Some(v)) = dt.parse_decimal_literal(raw_sql.trim()) {
                v
            } else {
                let val = check_finite_float(expr.eval_constant()?)?;
                if let Value::Text(s) = &val
                    && dt != rizzdb_core::DataType::Text
                {
                    match dt.parse_assignment_value(s) {
                        Ok(parsed_val) => parsed_val,
                        Err(Error::NumericOverflow) => return Err(Error::NumericOverflow),
                        Err(_) => val.coerce_numeric_literal(dt)?,
                    }
                } else {
                    val.coerce_numeric_literal(dt)?
                }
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
    pub fn check_row(&self, def: &TableDef, row: &Row) -> Result<()> {
        if self.checks.is_empty() {
            return Ok(());
        }
        for (name, expr) in &self.checks {
            let val = expr.eval_row(def, row, None)?;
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
    pub fn finalize_insert_row(&self, def: &TableDef, mut values: Vec<Value>) -> Result<Row> {
        def.apply_type_bounds(&mut values)?;
        let row = Row::new(values);
        def.check_row(&row)?;
        self.check_row(def, &row)?;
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
    /// against `pool` (when supplied explicitly) or the active query budget otherwise.
    pub fn defer_row_id(
        &mut self,
        row_id: rizzdb_core::RowId,
        pool: Option<&std::sync::Arc<crate::QueryMemoryPool>>,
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
            crate::budget::charge_checked(step)?;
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
            self.defer_row_id(rid, pool)?;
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
        for rid in self.deferred_row_ids {
            crate::budget::check_cancel()?;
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
    let _clock = expr_eval::StatementClockGuard::enter();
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
        let parsed = parse_sql_expr(expr_sql)?;
        let bound = RowExpr::bind(&parsed, RowScope::Constant, DEFAULT_CLAUSE)?;
        let sample = if let Ok(Some(v)) = col.data_type.parse_decimal_literal(expr_sql.trim()) {
            v
        } else {
            let v = check_finite_float(bound.eval_constant()?)?;
            if let Value::Text(s) = &v
                && col.data_type != rizzdb_core::DataType::Text
            {
                match col.data_type.parse_assignment_value(s) {
                    Ok(parsed_val) => parsed_val,
                    Err(Error::NumericOverflow) => return Err(Error::NumericOverflow),
                    Err(_) => v.coerce_numeric_literal(col.data_type)?,
                }
            } else {
                v.coerce_numeric_literal(col.data_type)?
            }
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
        map.insert(cid, expr_sql.clone());
    }
    let mut validated_checks = Vec::with_capacity(checks.len());
    for chk in checks {
        let parsed = parse_sql_expr(&chk.expr)?;
        RowExpr::bind(
            &parsed,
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

pub(super) fn validate_table_checks(def: &TableDef) -> Result<()> {
    if def.constraints.checks.is_empty() {
        return Ok(());
    }
    let binder = LazyRowBinder::new(RowScope::Table(def));
    for chk in &def.constraints.checks {
        binder.bind(&parse_sql_expr(&chk.expr)?, CHECK_CLAUSE)?;
    }
    Ok(())
}

fn resolve_insert_value(
    val: &InsertValue,
    target: DataType,
    def: &TableDef,
    compiled: &CompiledTableConstraints,
    slot: ColumnId,
    params: &[Value],
) -> Result<Value> {
    match val {
        InsertValue::Default => compiled.eval_default(def, slot),
        InsertValue::DecimalText(s) => {
            if let Some(v) = target.parse_decimal_literal(s)? {
                return Ok(v);
            }
            parse_finite_float_text(s)?.coerce_numeric_literal(target)
        }
        InsertValue::Expr(expr) => {
            if let SqlExpr::Literal(Value::Text(s)) = expr
                && target != DataType::Text
            {
                return target.parse_assignment_value(s);
            }
            let bound = subst_expr(expr, params)?;
            let evaluated = match &bound {
                SqlExpr::Literal(v) => check_finite_float(v.clone())?,
                _ => check_finite_float(
                    RowExpr::bind(&bound, RowScope::Constant, VALUES_CLAUSE)?.eval_constant()?,
                )?,
            };
            evaluated.coerce_numeric_literal(target)
        }
    }
}

fn init_insert_row(
    def: &TableDef,
    compiled: &CompiledTableConstraints,
    specified: &[bool],
) -> Result<Vec<Value>> {
    let mut full = Vec::with_capacity(def.columns.len());
    for (i, &is_spec) in specified.iter().enumerate() {
        let cid = ColumnId::new(u16::try_from(i).expect("columns fit in u16"));
        if def.is_dropped(cid) || is_spec {
            full.push(Value::Null);
        } else {
            full.push(compiled.eval_default(def, cid)?);
        }
    }
    Ok(full)
}

enum ConflictArbiter {
    PrimaryKey,
    UniqueIndex(rizzdb_core::IndexId),
    Any(Vec<rizzdb_core::IndexId>),
}

enum BoundConflictAction {
    DoNothing,
    DoUpdate {
        assignments: Vec<(ColumnId, BoundUpdateExpr)>,
        filter: Option<RowExpr>,
    },
}

struct CompiledOnConflict {
    arbiter: ConflictArbiter,
    action: BoundConflictAction,
}

fn bind_conflict_update_expr(
    expr: &SqlUpdateExpr,
    binder: &LazyRowBinder<'_>,
    target_type: DataType,
    params: &[Value],
) -> Result<BoundUpdateExpr> {
    match expr {
        SqlUpdateExpr::Default => Ok(BoundUpdateExpr::Default),
        SqlUpdateExpr::DecimalLiteral(s) => {
            if let Some(val) = target_type.parse_decimal_literal(s)? {
                return Ok(BoundUpdateExpr::Literal(val));
            }
            Ok(BoundUpdateExpr::Literal(parse_finite_float_text(s)?))
        }
        SqlUpdateExpr::Expr(e) => {
            if let SqlExpr::Literal(Value::Text(s)) = e
                && target_type != DataType::Text
            {
                return Ok(BoundUpdateExpr::Literal(
                    target_type.parse_assignment_value(s)?,
                ));
            }
            let bound = subst_expr(e, params)?;
            if let SqlExpr::Literal(v) = &bound {
                return Ok(BoundUpdateExpr::Literal(check_finite_float(v.clone())?));
            }
            Ok(BoundUpdateExpr::Expr(binder.bind(
                &bound,
                row_clause("in ON CONFLICT DO UPDATE SET"),
            )?))
        }
    }
}

fn compile_on_conflict(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    def: &TableDef,
    clause: &OnConflictClause,
    params: &[Value],
) -> Result<CompiledOnConflict> {
    let unique_ixs: Vec<rizzdb_core::IndexDef> = txn.active_unique_indexes_of(table_id);
    let arbiter = match &clause.target_columns {
        None => ConflictArbiter::Any(unique_ixs.iter().map(|ix| ix.id).collect()),
        Some(cols) => {
            if cols.is_empty() {
                return Err(Error::InvalidQuery {
                    message: "ON CONFLICT column list cannot be empty".to_owned(),
                });
            }
            let mut target_ids = Vec::with_capacity(cols.len());
            for name in cols {
                let cid = live_col_ci(def, name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if target_ids.contains(&cid) {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "column {name:?} specified more than once in ON CONFLICT target"
                        ),
                    });
                }
                target_ids.push(cid);
            }
            target_ids.sort();
            let mut pk_sorted = def.primary_key.clone();
            pk_sorted.sort();
            if !pk_sorted.is_empty() && target_ids == pk_sorted {
                ConflictArbiter::PrimaryKey
            } else if let Some(ix) = unique_ixs.iter().find(|ix| {
                let mut ix_cols = ix.columns().to_vec();
                ix_cols.sort();
                ix_cols == target_ids
            }) {
                ConflictArbiter::UniqueIndex(ix.id)
            } else {
                return Err(Error::InvalidQuery {
                    message:
                        "there is no unique or exclusion constraint matching the ON CONFLICT specification"
                            .to_owned(),
                });
            }
        }
    };

    let action = match &clause.action {
        ConflictAction::DoNothing => BoundConflictAction::DoNothing,
        ConflictAction::DoUpdate {
            assignments,
            filter,
        } => {
            let binder = LazyRowBinder::new(RowScope::Conflict(def));
            let mut bound_assignments = Vec::with_capacity(assignments.len());
            for (col_name, expr) in assignments {
                let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                if bound_assignments.iter().any(|(prev, _)| *prev == cid) {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "column {col_name:?} assigned more than once in ON CONFLICT DO UPDATE"
                        ),
                    });
                }
                let ty = def.columns[cid.index()].data_type;
                bound_assignments
                    .push((cid, bind_conflict_update_expr(expr, &binder, ty, params)?));
            }
            let bound_filter = filter
                .as_ref()
                .map(|f| -> Result<RowExpr> {
                    let b = subst_expr(f, params)?;
                    binder.bind(&b, row_clause("in ON CONFLICT WHERE"))
                })
                .transpose()?;
            BoundConflictAction::DoUpdate {
                assignments: bound_assignments,
                filter: bound_filter,
            }
        }
    };

    Ok(CompiledOnConflict { arbiter, action })
}

fn probe_conflict_row(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    def: &TableDef,
    arbiter: &ConflictArbiter,
    proposed: &Row,
) -> Result<Option<rizzdb_core::RowId>> {
    let probe_pk = || -> Result<Option<rizzdb_core::RowId>> {
        if !def.has_primary_key() {
            return Ok(None);
        }
        let mut pk_vals = Vec::with_capacity(def.primary_key.len());
        for &cid in &def.primary_key {
            let v = proposed.slot(def, cid);
            if matches!(v, Value::Null) {
                return Ok(None);
            }
            pk_vals.push(v.clone());
        }
        txn.row_id_by_pk(table_id, &pk_vals)
    };
    match arbiter {
        ConflictArbiter::PrimaryKey => probe_pk(),
        ConflictArbiter::UniqueIndex(ix_id) => {
            txn.row_id_by_unique_index(table_id, *ix_id, proposed)
        }
        ConflictArbiter::Any(ix_ids) => {
            if let Some(rid) = probe_pk()? {
                return Ok(Some(rid));
            }
            for &ix_id in ix_ids {
                if let Some(rid) = txn.row_id_by_unique_index(table_id, ix_id, proposed)? {
                    return Ok(Some(rid));
                }
            }
            Ok(None)
        }
    }
}

enum BoundReturningItem {
    Wildcard,
    Column(ColumnId),
    Expr(RowExpr),
}

fn project_returning_rows(
    def: &TableDef,
    items: &[SelectItem],
    rows: &[Row],
    params: &[Value],
) -> Result<ResultSet> {
    // Parameters are substituted first: a bound row expression evaluates without them.
    let substituted;
    let items = if params.is_empty() {
        items
    } else {
        substituted = items
            .iter()
            .map(|item| match item {
                SelectItem::Expr { expr, alias } => Ok(SelectItem::Expr {
                    expr: subst_expr(expr, params)?,
                    alias: alias.clone(),
                }),
                other => Ok(other.clone()),
            })
            .collect::<Result<Vec<_>>>()?;
        &substituted
    };
    let bound = rizzdb_sql::row_bind::bind_returning(def, items, &mut [])?;
    let mut meta = bound.columns;
    let bound_items: Vec<BoundReturningItem> = bound
        .items
        .into_iter()
        .map(|item| match item {
            rizzdb_sql::row_bind::ReturningItem::Wildcard => BoundReturningItem::Wildcard,
            rizzdb_sql::row_bind::ReturningItem::Expr(e) => match (&e.expr, e.inputs.as_slice()) {
                (rizzdb_sql::TypedExpr::Column(_), &[(false, cid)]) => {
                    BoundReturningItem::Column(cid)
                }
                _ => BoundReturningItem::Expr(e),
            },
        })
        .collect();
    if rows.is_empty() {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    let live_ids: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    for row in rows {
        crate::budget::check_cancel()?;
        let mut vals = Vec::with_capacity(meta.len());
        for item in &bound_items {
            match item {
                BoundReturningItem::Wildcard => {
                    for &cid in &live_ids {
                        vals.push(row.slot(def, cid).clone());
                    }
                }
                BoundReturningItem::Column(cid) => vals.push(row.slot(def, *cid).clone()),
                BoundReturningItem::Expr(expr) => {
                    let v = check_finite_float(expr.eval_row(def, row, None)?)?;
                    vals.push(v);
                }
            }
        }
        crate::budget::charge_checked(crate::budget::row_values_bytes(&vals))?;
        out_rows.push(vals);
    }
    expr_eval::reconcile_result_columns(&mut meta, &mut out_rows)?;
    Ok(ResultSet::from_rows(meta, out_rows))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_insert(
    txn: &mut Txn<'_>,
    table: &str,
    columns: Option<&[String]>,
    source: &InsertSource,
    on_conflict: Option<&OnConflictClause>,
    returning: Option<&[SelectItem]>,
    params: &[Value],
) -> Result<SqlResult> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let compiled = CompiledTableConstraints::compile(&def)?;
    let compiled_conflict = on_conflict
        .map(|oc| compile_on_conflict(txn, table_id, &def, oc, params))
        .transpose()?;
    let target_slots: Vec<ColumnId> = match columns {
        None => def.live_columns().map(|(id, _)| id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = live_col_ci(&def, name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        message: format!("column {name:?} specified more than once in INSERT"),
                    });
                }
                ids.push(id);
            }
            ids
        }
    };
    let mut specified = vec![false; def.columns.len()];
    for &slot in &target_slots {
        specified[slot.index()] = true;
    }

    let mut affected = 0usize;
    let mut returned_rows: Vec<Row> = Vec::new();
    let collect_returning = returning.is_some();
    let mut fk_validator = InsertFkValidator::new(&def);
    let has_parent_refs = compiled_conflict.is_some() && fk::has_referencing_fks(txn, table_id);
    let mut parent_updates: Vec<(Row, Row)> = Vec::new();
    let track_cardinality = matches!(
        compiled_conflict.as_ref().map(|oc| &oc.action),
        Some(BoundConflictAction::DoUpdate { .. })
    );
    let mut affected_targets: std::collections::HashSet<rizzdb_core::RowId> =
        std::collections::HashSet::new();

    let mut insert_one = |txn: &mut Txn<'_>, proposed: Row| -> Result<()> {
        crate::budget::check_cancel()?;
        // PostgreSQL validates NOT NULL (23502) and CHECK (23514) on every proposed row before
        // probing conflict arbiters (enforced by `finalize_insert_row`), even for `DO NOTHING` or
        // when `DO UPDATE SET` would rewrite the offending column. Foreign-key checks remain
        // deferred to rows actually written.
        if let Some(oc) = &compiled_conflict
            && let Some(existing_rid) =
                probe_conflict_row(txn, table_id, &def, &oc.arbiter, &proposed)?
        {
            match &oc.action {
                BoundConflictAction::DoNothing => return Ok(()),
                BoundConflictAction::DoUpdate {
                    assignments,
                    filter,
                } => {
                    if affected_targets.contains(&existing_rid) {
                        return Err(Error::CardinalityViolation {
                            message:
                                "ON CONFLICT DO UPDATE command cannot affect row a second time"
                                    .to_owned(),
                        });
                    }
                    let Some(existing) = txn.get(table_id, existing_rid)? else {
                        return Err(Error::InvalidQuery {
                            message: "conflicting row disappeared during ON CONFLICT DO UPDATE"
                                .to_owned(),
                        });
                    };
                    if let Some(cond) = filter {
                        let v = cond.eval_row(&def, &existing, Some(&proposed))?;
                        if !expr_eval::expect_bool_condition(v, "ON CONFLICT WHERE")? {
                            return Ok(());
                        }
                    }
                    let mut values: Vec<Value> = (0..def.columns.len())
                        .map(|i| {
                            existing
                                .slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                                .clone()
                        })
                        .collect();
                    for (cid, expr) in assignments {
                        let v = match expr {
                            BoundUpdateExpr::Default => compiled.eval_default(&def, *cid)?,
                            BoundUpdateExpr::Literal(lit) => lit.clone(),
                            BoundUpdateExpr::Expr(e) => {
                                check_finite_float(e.eval_row(&def, &existing, Some(&proposed))?)?
                            }
                        };
                        values[cid.index()] =
                            v.coerce_numeric_literal(def.columns[cid.index()].data_type)?;
                    }
                    let updated = compiled.finalize_insert_row(&def, values)?;
                    if collect_returning {
                        crate::budget::charge_checked(crate::budget::row_values_bytes(
                            updated.values(),
                        ))?;
                        returned_rows.push(updated.clone());
                    }
                    fk_validator.defer_row_id(existing_rid, None)?;
                    if has_parent_refs {
                        crate::budget::charge_checked(
                            crate::budget::row_values_bytes(existing.values())
                                .saturating_add(crate::budget::row_values_bytes(updated.values())),
                        )?;
                        parent_updates.push((existing, updated.clone()));
                    }
                    txn.update(table_id, existing_rid, updated)?;
                    crate::budget::charge_checked(
                        std::mem::size_of::<rizzdb_core::RowId>().saturating_mul(2),
                    )?;
                    affected_targets.insert(existing_rid);
                    affected += 1;
                    return Ok(());
                }
            }
        }
        if collect_returning {
            crate::budget::charge_checked(crate::budget::row_values_bytes(proposed.values()))?;
            returned_rows.push(proposed.clone());
        }
        let inserted_rid = txn.insert(table_id, proposed)?;
        fk_validator.defer_row_id(inserted_rid, None)?;
        if track_cardinality {
            crate::budget::charge_checked(
                std::mem::size_of::<rizzdb_core::RowId>().saturating_mul(2),
            )?;
            affected_targets.insert(inserted_rid);
        }
        affected += 1;
        Ok(())
    };

    match source {
        InsertSource::Values(rows) => {
            for row_vals in rows {
                crate::budget::check_cancel()?;
                if row_vals.len() > target_slots.len()
                    || (columns.is_some() && row_vals.len() != target_slots.len())
                {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "INSERT expected {} values, got {}",
                            target_slots.len(),
                            row_vals.len()
                        ),
                    });
                }
                let mut full = if row_vals.len() < target_slots.len() {
                    let mut row_specified = vec![false; def.columns.len()];
                    for &slot in &target_slots[..row_vals.len()] {
                        row_specified[slot.index()] = true;
                    }
                    init_insert_row(&def, &compiled, &row_specified)?
                } else {
                    init_insert_row(&def, &compiled, &specified)?
                };
                for (&slot, item) in target_slots.iter().zip(row_vals) {
                    full[slot.index()] = resolve_insert_value(
                        item,
                        def.columns[slot.index()].data_type,
                        &def,
                        &compiled,
                        slot,
                        params,
                    )?;
                }
                let row = compiled.finalize_insert_row(&def, full)?;
                insert_one(txn, row)?;
            }
        }
        InsertSource::Select(sel) => {
            let bound_sel = subst_select(sel, params)?;
            let rs = exec_select(txn, &bound_sel)?;
            if rs.columns().len() != target_slots.len() {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "INSERT ... SELECT expected {} columns, got {}",
                        target_slots.len(),
                        rs.columns().len()
                    ),
                });
            }
            // Materialize the source query before mutating the target table so self-insert
            // (`INSERT INTO t SELECT ... FROM t`) reads a stable snapshot.
            crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
            let src_rows = rs.to_rows();
            for src_row in src_rows {
                crate::budget::check_cancel()?;
                let mut full = init_insert_row(&def, &compiled, &specified)?;
                for (&slot, val) in target_slots.iter().zip(src_row) {
                    let v = check_finite_float(val)?;
                    full[slot.index()] =
                        v.coerce_numeric_literal(def.columns[slot.index()].data_type)?;
                }
                let row = compiled.finalize_insert_row(&def, full)?;
                insert_one(txn, row)?;
            }
        }
    }
    if !parent_updates.is_empty() {
        fk::enforce_parent_update(txn, table_id, &def, &parent_updates, 0)?;
    }
    fk_validator.finish(txn, table_id, &def, None)?;
    if let Some(ret_items) = returning {
        Ok(SqlResult::Query(project_returning_rows(
            &def,
            ret_items,
            &returned_rows,
            params,
        )?))
    } else {
        Ok(SqlResult::Affected(affected))
    }
}

enum BoundUpdateExpr {
    Default,
    Literal(Value),
    Expr(RowExpr),
}

fn bind_update_expr(
    expr: &SqlUpdateExpr,
    binder: &LazyRowBinder<'_>,
    target_type: DataType,
    params: &[Value],
) -> Result<BoundUpdateExpr> {
    match expr {
        SqlUpdateExpr::Default => Ok(BoundUpdateExpr::Default),
        SqlUpdateExpr::DecimalLiteral(s) => {
            if let Some(val) = target_type.parse_decimal_literal(s)? {
                return Ok(BoundUpdateExpr::Literal(val));
            }
            Ok(BoundUpdateExpr::Literal(parse_finite_float_text(s)?))
        }
        SqlUpdateExpr::Expr(e) => {
            if let SqlExpr::Literal(Value::Text(s)) = e
                && target_type != DataType::Text
            {
                return Ok(BoundUpdateExpr::Literal(
                    target_type.parse_assignment_value(s)?,
                ));
            }
            let bound = subst_expr(e, params)?;
            if let SqlExpr::Literal(v) = &bound {
                return Ok(BoundUpdateExpr::Literal(check_finite_float(v.clone())?));
            }
            Ok(BoundUpdateExpr::Expr(
                binder.bind(&bound, row_clause("in UPDATE SET expression"))?,
            ))
        }
    }
}

fn eval_bound_update_expr(
    expr: &BoundUpdateExpr,
    def: &TableDef,
    compiled: &CompiledTableConstraints,
    col_id: ColumnId,
    row: &Row,
) -> Result<Value> {
    match expr {
        BoundUpdateExpr::Default => compiled.eval_default(def, col_id),
        BoundUpdateExpr::Literal(v) => Ok(v.clone()),
        BoundUpdateExpr::Expr(e) => check_finite_float(e.eval_row(def, row, None)?),
    }
}

/// The primary keys of the rows of `table` that pass `filter` (all rows without one), found
/// as a `SELECT` of the key with this filter finds them: by the planner's access path (an
/// index, a key range, a columnar scan with pushed predicates), in batches, with the
/// transaction's own writes. Used as fallback when a filter needs subqueries or expression
/// evaluation outside the physical planner.
fn keys_matching(
    txn: &Txn<'_>,
    table: &str,
    def: &rizzdb_core::TableDef,
    filter: Option<&SqlExpr>,
) -> Result<Vec<Vec<Value>>> {
    let items = def
        .primary_key
        .iter()
        // ast: builds a statement for the binder.
        .map(|id| SelectItem::Column {
            col: ColRef {
                table: None,
                column: def.columns[id.index()].name.clone(),
            },
            alias: None,
        })
        .collect();
    let select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items,
        from: Some(TableRef {
            name: table.to_owned(),
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let rs = exec_select(txn, &select)?;
    crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
    Ok(rs.to_rows())
}

fn row_ids_matching_keyless(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    table: &str,
    def: &rizzdb_core::TableDef,
    filter: Option<&SqlExpr>,
) -> Result<Vec<rizzdb_core::RowId>> {
    crate::budget::check_cancel()?;
    if filter.is_none() {
        let mut ids = Vec::new();
        txn.scan_chunks(table_id, |chunk| {
            crate::budget::check_cancel()?;
            if !chunk.is_empty() {
                crate::budget::charge_checked(
                    chunk
                        .len()
                        .saturating_mul(std::mem::size_of::<rizzdb_core::RowId>()),
                )?;
                ids.extend(chunk.into_iter().map(|(id, _)| id));
            }
            Ok(true)
        })?;
        return Ok(ids);
    }
    let live: Vec<(ColumnId, String, rizzdb_core::DataType)> = def
        .live_columns()
        .map(|(cid, col)| (cid, col.name.clone(), col.data_type))
        .collect();
    let mut rid_col = "__rizzdb_rowid".to_owned();
    let mut suffix = 0usize;
    while live
        .iter()
        .any(|(_, name, _)| name.eq_ignore_ascii_case(&rid_col))
    {
        suffix += 1;
        rid_col = format!("__rizzdb_rowid_{suffix}");
    }
    let mut meta: Vec<(String, rizzdb_core::DataType)> = Vec::with_capacity(live.len() + 1);
    meta.push((rid_col.clone(), rizzdb_core::DataType::Int64));
    for (_, name, dt) in &live {
        meta.push((name.clone(), *dt));
    }
    let mut rows = Vec::new();
    txn.scan_chunks(table_id, |chunk| {
        for (id, row) in chunk {
            crate::budget::check_cancel()?;
            let mut vals = Vec::with_capacity(live.len() + 1);
            vals.push(Value::Int64(id.sequence.cast_signed()));
            for (cid, _, _) in &live {
                vals.push(row.slot(def, *cid).clone());
            }
            crate::budget::charge_checked(crate::budget::row_values_bytes(&vals))?;
            rows.push(vals);
        }
        Ok(true)
    })?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let vtable_name = format!("__rizzdb_dml_src_{}", table_id.get());
    let select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        // ast: builds a statement for the binder.
        items: vec![SelectItem::Column {
            col: ColRef {
                table: None,
                column: rid_col,
            },
            alias: None,
        }],
        from: Some(TableRef {
            name: vtable_name.clone(),
            alias: Some(table.to_owned()),
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let rs = subquery::exec_select_with_virtual_table(
        txn,
        &vtable_name,
        ResultSet::from_rows(meta, rows),
        &select,
    )?;
    let mut ids = Vec::new();
    for r in rs.to_rows() {
        crate::budget::check_cancel()?;
        if let Some(Value::Int64(seq)) = r.first() {
            ids.push(rizzdb_core::RowId::new(seq.cast_unsigned()));
        }
    }
    Ok(ids)
}

/// Outputs the first column the bound filter reads, so the target scan projects no column
/// beyond what the predicate needs.
fn project_first_filter_column(bound: &mut rizzdb_sql::BoundSelect, def: &TableDef) {
    fn first(e: &rizzdb_sql::TypedExpr) -> Option<rizzdb_sql::ColumnBinding> {
        if let rizzdb_sql::TypedExpr::Column(b) = e
            && b.depth == 0
        {
            return Some(*b);
        }
        let mut hit = None;
        e.for_each_child(|c| {
            if hit.is_none() {
                hit = first(c);
            }
        });
        hit
    }
    let Some(b) = bound.filter.as_ref().and_then(first) else {
        return;
    };
    let Some((_, col)) = def.live_columns().nth(b.slot.0) else {
        return;
    };
    if let [p] = bound.projections.as_mut_slice() {
        *p = rizzdb_sql::BoundProjection {
            name: col.name.clone(),
            expr: rizzdb_sql::TypedExpr::Column(b),
            data_type: b.data_type,
        };
    }
}

enum DmlTarget {
    Empty,
    RowIds(Vec<rizzdb_core::RowId>),
    RowScan {
        pushdown: Vec<rizzdb_core::ValueRange>,
        filter: Option<crate::BoundExpr>,
    },
}

/// Plans how an `UPDATE` or `DELETE` locates its target rows:
/// - Single-PK equality uses `row_id_by_pk` without decoding the row.
/// - Full-table scans on row-primary tables return `DmlTarget::RowScan` so the write executes
///   in one pass without re-reading evicted blocks.
/// - Column-primary scans and selective index/range scans return matching `RowId`s directly.
/// - Subqueries and expression filters outside the physical planner fall back to `keys_matching`
///   (or `row_ids_matching_keyless` when the table has no primary key).
fn plan_dml_target(
    txn: &Txn<'_>,
    table_id: rizzdb_core::TableId,
    table: &str,
    def: &rizzdb_core::TableDef,
    filter: Option<&SqlExpr>,
    allow_row_scan: bool,
) -> Result<DmlTarget> {
    if let Some((_, pk_val)) = filter.and_then(|f| rizzdb_sql::key_lookup::point_key(def, f)) {
        return Ok(
            match txn.row_id_by_pk(table_id, std::slice::from_ref(pk_val))? {
                Some(row_id) => DmlTarget::RowIds(vec![row_id]),
                None => DmlTarget::Empty,
            },
        );
    }
    let probe_col = def
        .primary_key
        .first()
        .map(|c| def.columns[c.index()].name.as_str())
        .or_else(|| def.live_columns().next().map(|(_, c)| c.name.as_str()))
        .ok_or_else(|| Error::InvalidSchema {
            message: format!("table {:?} has no live columns", def.name),
        })?;
    let select = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        // ast: builds a statement for the binder.
        items: vec![SelectItem::Column {
            col: ColRef {
                table: None,
                column: probe_col.to_owned(),
            },
            alias: None,
        }],
        from: Some(TableRef {
            name: table.to_owned(),
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let plain = if subquery::select_has_subqueries(&select) {
        None
    } else {
        let mut bound = rizzdb_sql::bind_and_coerce_select(
            &ReaderCatalog(txn),
            &select,
            rizzdb_sql::BindMode::Strict,
            &mut [],
        )?;
        project_first_filter_column(&mut bound, def);
        rizzdb_sql::lower_select(&bound).ok()
    };
    if let Some(logical) = plain {
        let opt = optimize(logical);
        crate::budget::check_cancel()?;
        if matches!(opt, LogicalPlan::Empty { .. }) {
            return Ok(DmlTarget::Empty);
        }
        if let Ok(mut physical) = plan_logical(txn, &opt) {
            if allow_row_scan && def.storage != rizzdb_core::TableStorage::Column {
                match &physical.scan {
                    crate::plan::Scan::TableColumns { pushdown, .. } => {
                        return Ok(DmlTarget::RowScan {
                            pushdown: pushdown.clone(),
                            filter: physical.query.filter.clone(),
                        });
                    }
                    crate::plan::Scan::RowFull => {
                        return Ok(DmlTarget::RowScan {
                            pushdown: Vec::new(),
                            filter: physical.query.filter.clone(),
                        });
                    }
                    _ => {}
                }
            }
            if physical.residual.is_none()
                && matches!(physical.scan, crate::plan::Scan::OrderedIndex { .. })
            {
                physical.needed.clear();
            }
            let ids = crate::exec::matching_row_ids(txn, &physical)?;
            return Ok(if ids.is_empty() {
                DmlTarget::Empty
            } else {
                DmlTarget::RowIds(ids)
            });
        }
    }
    if !def.has_primary_key() {
        let ids = row_ids_matching_keyless(txn, table_id, table, def, filter)?;
        return Ok(if ids.is_empty() {
            DmlTarget::Empty
        } else {
            DmlTarget::RowIds(ids)
        });
    }
    let keys = keys_matching(txn, table, def, filter)?;
    let mut ids = Vec::with_capacity(keys.len());
    for key in keys {
        crate::budget::check_cancel()?;
        if let Some(id) = txn.row_id_by_pk(table_id, &key)? {
            ids.push(id);
        }
    }
    Ok(if ids.is_empty() {
        DmlTarget::Empty
    } else {
        DmlTarget::RowIds(ids)
    })
}

fn eval_row_filter(
    filter: Option<&crate::BoundExpr>,
    def: &rizzdb_core::TableDef,
    row: &Row,
) -> Result<bool> {
    crate::budget::check_cancel()?;
    Ok(match filter {
        None => true,
        Some(expr) => matches!(
            rizzdb_sql::eval_table_row_expr(expr, def, row),
            Value::Bool(true)
        ),
    })
}

pub(super) fn exec_update(
    txn: &mut Txn<'_>,
    table: &str,
    assignments: &[(String, SqlUpdateExpr)],
    filter: Option<&SqlExpr>,
    returning: Option<&[SelectItem]>,
    params: &[Value],
) -> Result<SqlResult> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let compiled = CompiledTableConstraints::compile(&def)?;
    let binder = LazyRowBinder::new(RowScope::Table(&def));
    let mut updates: Vec<(ColumnId, BoundUpdateExpr)> = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let id = live_col_ci(&def, name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        if updates.iter().any(|(prev, _)| *prev == id) {
            return Err(Error::InvalidQuery {
                message: format!("column {name:?} assigned more than once in UPDATE"),
            });
        }
        let target_ty = def.columns[id.index()].data_type;
        updates.push((id, bind_update_expr(expr, &binder, target_ty, params)?));
    }
    let updated_cols: Vec<ColumnId> = updates.iter().map(|(id, _)| *id).collect();
    let any_pk = updated_cols.iter().any(|id| def.is_key_column(*id));
    let has_child_fks = def
        .constraints
        .foreign_keys
        .iter()
        .any(|fk| fk.columns.iter().any(|c| updated_cols.contains(c)));
    let has_parent_refs = fk::has_referencing_fks_on_cols(txn, table_id, &updated_cols);
    let needs_row_level = any_pk || has_child_fks || has_parent_refs;
    let target = plan_dml_target(txn, table_id, table, &def, filter, !needs_row_level)?;
    if matches!(target, DmlTarget::Empty) {
        return if let Some(ret_items) = returning {
            Ok(SqlResult::Query(project_returning_rows(
                &def,
                ret_items,
                &[],
                params,
            )?))
        } else {
            Ok(SqlResult::Affected(0))
        };
    }
    if !needs_row_level {
        let mut changed_cols: Vec<ColumnId> = Vec::with_capacity(updates.len());
        let mut slot_pos: Vec<usize> = Vec::with_capacity(updates.len());
        for (id, _) in &updates {
            let pos = match changed_cols.iter().position(|c| c == id) {
                Some(p) => p,
                None => {
                    let p = changed_cols.len();
                    changed_cols.push(*id);
                    p
                }
            };
            slot_pos.push(pos);
        }
        let collect_returning = returning.is_some();
        let returned_rows: std::cell::RefCell<Vec<Row>> = std::cell::RefCell::new(Vec::new());
        let eval_and_check = |row: &Row, out: &mut [Value]| -> Result<()> {
            crate::budget::check_cancel()?;
            for ((id, expr), &pos) in updates.iter().zip(&slot_pos) {
                let v = eval_bound_update_expr(expr, &def, &compiled, *id, row)?;
                let coerced = v.coerce_numeric_literal(def.columns[id.index()].data_type)?;
                out[pos] = if let Some(&bound) = def.constraints.type_bounds.get(id) {
                    bound.enforce_assignment(coerced)?
                } else {
                    coerced
                };
            }
            if compiled.has_checks() || collect_returning {
                let mut candidate: Vec<Value> = (0..def.columns.len())
                    .map(|i| {
                        row.slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                            .clone()
                    })
                    .collect();
                for ((id, _), &pos) in updates.iter().zip(&slot_pos) {
                    candidate[id.index()] = out[pos].clone();
                }
                let candidate_row = Row::new(candidate);
                if compiled.has_checks() {
                    compiled.check_row(&def, &candidate_row)?;
                }
                if collect_returning {
                    crate::budget::charge_checked(crate::budget::row_values_bytes(
                        candidate_row.values(),
                    ))?;
                    returned_rows.borrow_mut().push(candidate_row);
                }
            }
            Ok(())
        };
        let affected = match target {
            DmlTarget::Empty => 0,
            DmlTarget::RowIds(ids) => {
                txn.update_batch_with(table_id, &ids, &changed_cols, eval_and_check)?
            }
            DmlTarget::RowScan {
                pushdown,
                filter: bound_filter,
            } => txn.update_rows_where(
                table_id,
                &changed_cols,
                &pushdown,
                |row| eval_row_filter(bound_filter.as_ref(), &def, row),
                eval_and_check,
            )?,
        };
        return if let Some(ret_items) = returning {
            Ok(SqlResult::Query(project_returning_rows(
                &def,
                ret_items,
                &returned_rows.into_inner(),
                params,
            )?))
        } else {
            Ok(SqlResult::Affected(affected))
        };
    }
    let DmlTarget::RowIds(ids) = target else {
        unreachable!("allow_row_scan is false when needs_row_level is true");
    };
    let mut affected = 0;
    let mut returned_rows = Vec::new();
    let mut fk_row_ids_to_check = Vec::new();
    let mut changed_pairs = Vec::new();
    let mut chunks = IdChunks::new(&ids);
    while let Some(id_chunk) = chunks.next_chunk() {
        crate::budget::check_cancel()?;
        let fetched = txn.get_many(table_id, id_chunk)?;
        let fetched_bytes = chunks.observe(&fetched);
        let mut chunk_guard = crate::budget::BudgetGuard::new();
        if crate::budget::metered() {
            chunk_guard.reserve(fetched_bytes)?;
        }
        for (row_id, row) in fetched {
            crate::budget::check_cancel()?;
            let mut values: Vec<Value> = (0..def.columns.len())
                .map(|i| {
                    row.slot(&def, ColumnId::new(u16::try_from(i).expect("fits")))
                        .clone()
                })
                .collect();
            for (id, expr) in &updates {
                let v = eval_bound_update_expr(expr, &def, &compiled, *id, &row)?;
                values[id.index()] = v.coerce_numeric_literal(def.columns[id.index()].data_type)?;
            }
            def.apply_type_bounds(&mut values)?;
            let new_row = Row::new(values);
            compiled.check_row(&def, &new_row)?;
            if returning.is_some() {
                crate::budget::charge_checked(crate::budget::row_values_bytes(new_row.values()))?;
                returned_rows.push(new_row.clone());
            }
            if has_child_fks {
                crate::budget::charge_checked(std::mem::size_of::<rizzdb_core::RowId>())?;
                fk_row_ids_to_check.push(row_id);
            }
            if has_parent_refs {
                crate::budget::charge_checked(
                    crate::budget::row_values_bytes(row.values())
                        .saturating_add(crate::budget::row_values_bytes(new_row.values())),
                )?;
                changed_pairs.push((row, new_row.clone()));
            }
            txn.update(table_id, row_id, new_row)?;
            affected += 1;
        }
    }
    if !changed_pairs.is_empty() {
        fk::enforce_parent_update(txn, table_id, &def, &changed_pairs, 0)?;
    }
    for rid in fk_row_ids_to_check {
        crate::budget::check_cancel()?;
        if let Some(cur) = txn.get(table_id, rid)? {
            fk::check_row_foreign_keys(txn, &def, &cur)?;
        }
    }
    if let Some(ret_items) = returning {
        Ok(SqlResult::Query(project_returning_rows(
            &def,
            ret_items,
            &returned_rows,
            params,
        )?))
    } else {
        Ok(SqlResult::Affected(affected))
    }
}

pub(super) fn exec_delete(
    txn: &mut Txn<'_>,
    table: &str,
    filter: Option<&SqlExpr>,
    returning: Option<&[SelectItem]>,
    params: &[Value],
) -> Result<SqlResult> {
    let _clock = expr_eval::StatementClockGuard::enter();
    let table_id = txn.table(table)?;
    let def = txn.table_def(table_id)?;
    let has_parent_refs = fk::has_referencing_fks(txn, table_id);
    let target = plan_dml_target(
        txn,
        table_id,
        table,
        &def,
        filter,
        returning.is_none() && !has_parent_refs,
    )?;
    if returning.is_some() || has_parent_refs {
        let rows = match target {
            DmlTarget::Empty => Vec::new(),
            DmlTarget::RowIds(ids) => {
                let mut deleted_rows = Vec::new();
                let mut chunks = IdChunks::new(&ids);
                while let Some(id_chunk) = chunks.next_chunk() {
                    crate::budget::check_cancel()?;
                    let fetched = txn.get_many(table_id, id_chunk)?;
                    let fetched_bytes = chunks.observe(&fetched);
                    if crate::budget::metered() {
                        crate::budget::charge_checked(fetched_bytes)?;
                    }
                    let del_ids: Vec<rizzdb_core::RowId> =
                        fetched.iter().map(|(id, _)| *id).collect();
                    if del_ids.len() == 1 {
                        txn.delete(table_id, del_ids[0])?;
                    } else if !del_ids.is_empty() {
                        txn.delete_batch(table_id, &del_ids)?;
                    }
                    deleted_rows.extend(fetched.into_iter().map(|(_, r)| r));
                }
                deleted_rows
            }
            DmlTarget::RowScan { .. } => {
                unreachable!("allow_row_scan is false when returning or referencing FKs exist")
            }
        };
        if has_parent_refs && !rows.is_empty() {
            fk::enforce_parent_delete(txn, table_id, &def, &rows, 0)?;
        }
        return if let Some(ret_items) = returning {
            Ok(SqlResult::Query(project_returning_rows(
                &def, ret_items, &rows, params,
            )?))
        } else {
            Ok(SqlResult::Affected(rows.len()))
        };
    }
    let affected = match target {
        DmlTarget::Empty => 0,
        DmlTarget::RowIds(ids) if ids.len() == 1 => {
            txn.delete(table_id, ids[0])?;
            1
        }
        DmlTarget::RowIds(ids) => txn.delete_batch(table_id, &ids)?,
        DmlTarget::RowScan {
            pushdown,
            filter: bound_filter,
        } => txn.delete_rows_where(table_id, &pushdown, |row| {
            eval_row_filter(bound_filter.as_ref(), &def, row)
        })?,
    };
    Ok(SqlResult::Affected(affected))
}

/// Row ids fetched in chunks sized by the bytes of the rows already read: at most 1,024 ids and
/// about [`ID_CHUNK_BYTES`] of rows, so a chunk of wide rows stays small before the query's
/// pool is charged for it (ADR-0067). The first chunk is small until a row size is known.
struct IdChunks<'a> {
    ids: &'a [rizzdb_core::RowId],
    next_len: usize,
}

/// Bytes of rows one [`IdChunks`] chunk aims at.
const ID_CHUNK_BYTES: usize = 4 << 20;

impl<'a> IdChunks<'a> {
    fn new(ids: &'a [rizzdb_core::RowId]) -> Self {
        Self { ids, next_len: 16 }
    }

    fn next_chunk(&mut self) -> Option<&'a [rizzdb_core::RowId]> {
        if self.ids.is_empty() {
            return None;
        }
        let (chunk, rest) = self.ids.split_at(self.next_len.min(self.ids.len()));
        self.ids = rest;
        Some(chunk)
    }

    /// Sizes the next chunk from `fetched`; returns its bytes.
    fn observe(&mut self, fetched: &[(rizzdb_core::RowId, rizzdb_core::Row)]) -> usize {
        let bytes: usize = fetched
            .iter()
            .map(|(_, r)| crate::budget::row_values_bytes(r.values()))
            .sum();
        let per_row = bytes.div_ceil(fetched.len().max(1)).max(1);
        self.next_len = (ID_CHUNK_BYTES / per_row).clamp(1, 1_024);
        bytes
    }
}
