//! Binding for DML statements (`INSERT`, `UPDATE`, `DELETE`) and `ON CONFLICT` / `RETURNING`.

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::{Box, String, ToOwned, Vec, format, vec};

use rizzdb_core::{DataType, Error, Result, Value};

use super::finalize::{check_final_types, finalize_expr, finalize_select};
use super::{BoundStatement, Parsed, alloc_param_slots};
use crate::CatalogLookup;
use crate::coercion::bind_and_coerce_select;
use crate::ir::{BindMode, BoundFrom, BoundSelect, ExprType, TypedExpr};

/// A bound `DELETE`: the rows it removes are the rows of [`Self::target`], a `SELECT` of every
/// live column of the table through the statement's `WHERE`.
#[derive(Clone, Debug)]
pub struct BoundDelete {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// `SELECT * FROM table WHERE ...`, coerced like a query.
    pub target: BoundSelect,
    /// The `RETURNING` list over each removed row.
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A bound `UPDATE`: the rows it changes are the rows of [`Self::target`], as for
/// [`BoundDelete`].
#[derive(Clone, Debug)]
pub struct BoundUpdate {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// `SELECT * FROM table WHERE ...`, coerced like a query.
    pub target: BoundSelect,
    /// Each assigned column and its new value, in statement order.
    pub assignments: Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    /// The table's `CHECK` constraints (name, expression over the new row).
    pub checks: Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    /// The `RETURNING` list over each new row.
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A bound `INSERT`.
#[derive(Clone, Debug)]
pub struct BoundInsert {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// The columns the source fills, in order.
    pub slots: Vec<rizzdb_core::ColumnId>,
    /// Optional `OVERRIDING {SYSTEM | USER} VALUE` modifier.
    pub overriding: Option<crate::parser::OverridingKind>,
    /// Identity columns whose `SELECT` source values are overridden with their `DEFAULT`.
    pub overridden_slots: Vec<rizzdb_core::ColumnId>,
    /// The rows to insert.
    pub source: BoundInsertSource,
    /// The default expression of each column that has one (SQL text, bound constant).
    pub defaults: Vec<(rizzdb_core::ColumnId, String, crate::row_bind::BoundRowExpr)>,
    /// The table's `CHECK` constraints (name, expression over the new row).
    pub checks: Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    /// `ON CONFLICT`: what a row that conflicts with an existing one does instead.
    pub on_conflict: Option<BoundOnConflict>,
    /// The `RETURNING` list over each new row.
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A bound `ON CONFLICT` clause.
#[derive(Clone, Debug)]
pub struct BoundOnConflict {
    /// The arbiter columns, sorted (`None`: any unique constraint).
    pub target: Option<Vec<rizzdb_core::ColumnId>>,
    /// `DO UPDATE`: the assignments over the existing and the `EXCLUDED` row, and the
    /// condition that must hold for the update; `None` is `DO NOTHING`.
    pub update: Option<ConflictUpdate>,
}

/// The assignments of `ON CONFLICT DO UPDATE` and its `WHERE` condition.
pub type ConflictUpdate = (
    Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    Option<crate::row_bind::BoundRowExpr>,
);

/// The rows an `INSERT` writes.
#[derive(Clone, Debug)]
pub enum BoundInsertSource {
    /// `VALUES`: each row's values for the leading slots (a short row leaves the rest to
    /// their defaults).
    Values(Vec<Vec<BoundAssign>>),
    /// A query whose columns fill the slots.
    Select(Box<BoundSelect>),
}

/// The new value of an assigned column.
#[derive(Clone, Debug)]
pub enum BoundAssign {
    /// `DEFAULT`: the column's default expression (its SQL text and the bound constant), or
    /// its storage default when it has none.
    Default(Option<(String, crate::row_bind::BoundRowExpr)>),
    /// A value fixed at binding: a decimal or text literal parsed for the column's type.
    Literal(Value),
    /// An expression over the old row (a constant in `VALUES`).
    Expr(crate::row_bind::BoundRowExpr),
}

/// `SELECT * FROM table [WHERE filter]`: the rows a `DELETE` or `UPDATE` of `table` targets.
fn target_select(
    table: &str,
    filter: Option<&crate::parser::SqlExpr>,
) -> crate::parser::SelectStmt {
    crate::parser::SelectStmt {
        ctes: Vec::new(),
        recursive: false,
        distinct: false,
        items: vec![crate::parser::SelectItem::Wildcard(None)],
        from: Some(crate::parser::TableRef {
            name: table.to_owned(),
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
            name_span: None,
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        windows: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

/// What a `DELETE` or `UPDATE` binds: its target `SELECT`, its table, the clauses `extra`
/// binds over the table's row, and its parameter types; `None` when the target is not a base
/// table. Binds twice when the statement has parameters, as [`bind`] does.
type Target<X> = (
    BoundSelect,
    rizzdb_core::TableId,
    alloc::sync::Arc<rizzdb_core::TableDef>,
    X,
    Vec<DataType>,
);

fn resolve_writable_table_id(
    catalog: &impl CatalogLookup,
    table: &str,
) -> Result<rizzdb_core::TableId> {
    match catalog.resolve_relation(table)? {
        crate::ResolvedRelation::Table { id, .. } => Ok(id),
        crate::ResolvedRelation::View { .. } => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("cannot modify view {table:?}"),
        }),
    }
}

fn bind_target<X>(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    filter: Option<&crate::parser::SqlExpr>,
    extra: impl Fn(&rizzdb_core::TableDef, &mut Vec<Option<DataType>>) -> Result<X>,
) -> Result<Option<Target<X>>> {
    // The row clauses bind before the filter, so their errors come first.
    let def = catalog.table_def(resolve_writable_table_id(catalog, table)?)?;
    let select = target_select(table, filter);
    let mut params = alloc_param_slots(parsed.param_count, param_hints)?;
    let bind_all = |params: &mut Vec<Option<DataType>>| -> Result<Option<_>> {
        let x = extra(&def, params)?;
        let target = bind_and_coerce_select(catalog, &select, BindMode::Strict, params)?;
        let Some(BoundFrom::Table { table_id, def, .. }) = &target.from else {
            return Ok(None);
        };
        let (table_id, def) = (*table_id, def.clone());
        Ok(Some((target, table_id, def, x)))
    };
    let Some(mut bound) = bind_all(&mut params)? else {
        return Ok(None);
    };
    if !params.is_empty() {
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        let Some(again) = bind_all(&mut params)? else {
            return Ok(None);
        };
        bound = again;
    }
    let (mut target, table, def, x) = bound;
    finalize_select(&mut target);
    check_final_types(&target)?;
    let params = params
        .into_iter()
        .map(|p| p.unwrap_or(DataType::Text))
        .collect();
    Ok(Some((target, table, def, x, params)))
}

pub(super) fn bind_delete(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    filter: Option<&crate::parser::SqlExpr>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    let bound = bind_target(
        parsed,
        catalog,
        param_hints,
        table,
        filter,
        |def, params| {
            returning
                .map(|items| {
                    let mut ret = crate::row_bind::bind_returning(catalog, def, items, params)?;
                    finalize_returning(&mut ret);
                    Ok::<_, Error>(ret)
                })
                .transpose()
        },
    )?;
    let Some((target, table, def, returning, params)) = bound else {
        return Ok(BoundStatement::Other(parsed.kind()));
    };
    Ok(BoundStatement::Delete(Box::new(BoundDelete {
        table,
        def,
        target,
        returning,
        params,
    })))
}

/// What [`bind_update`] binds over the row.
type UpdateClauses = (
    Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    Option<crate::row_bind::BoundReturning>,
);

#[allow(clippy::too_many_arguments)]
pub(super) fn bind_update(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    assignments: &[(String, crate::parser::SqlUpdateExpr)],
    filter: Option<&crate::parser::SqlExpr>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    let bound = bind_target(
        parsed,
        catalog,
        param_hints,
        table,
        filter,
        |def, params| update_clauses(catalog, def, assignments, returning, params),
    )?;
    let Some((target, table, def, (assignments, checks, returning), params)) = bound else {
        return Ok(BoundStatement::Other(parsed.kind()));
    };
    Ok(BoundStatement::Update(Box::new(BoundUpdate {
        table,
        def,
        target,
        assignments,
        checks,
        returning,
        params,
    })))
}

fn update_clauses(
    catalog: &impl CatalogLookup,
    def: &rizzdb_core::TableDef,
    assignments: &[(String, crate::parser::SqlUpdateExpr)],
    returning: Option<&[crate::parser::SelectItem]>,
    params: &mut [Option<DataType>],
) -> Result<UpdateClauses> {
    use crate::parser::{SqlExpr, SqlUpdateExpr};
    use crate::row_bind::{RowBinder, RowClause, RowScope};
    let binder = RowBinder::new(RowScope::Table(def))?;
    let set = RowClause {
        place: "in UPDATE SET expression",
        params: true,
        subqueries: true,
    };
    let mut out: Vec<(rizzdb_core::ColumnId, BoundAssign)> = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let id = def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        if out.iter().any(|(prev, _)| *prev == id) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("column {name:?} assigned more than once in UPDATE"),
            });
        }
        let ty = def.columns[id.index()].data_type;
        let assign = match expr {
            SqlUpdateExpr::Default => {
                BoundAssign::Default(match def.constraints.default_exprs.get(&id) {
                    Some(sql) => Some((sql.clone(), bind_default(sql)?)),
                    None => None,
                })
            }
            SqlUpdateExpr::DecimalLiteral(text) => {
                let v = match ty.parse_decimal_literal(text)? {
                    Some(v) => v,
                    None => finite_float(text)?.coerce_numeric_literal(ty)?,
                };
                check_assign_literal(id, ty, &v)?;
                BoundAssign::Literal(v)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(Value::Text(text)))
                if ty != DataType::Text && !is_tz_sensitive_target(ty) =>
            {
                BoundAssign::Literal(ty.parse_assignment_value(text)?)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(v))
                if !(matches!(v, Value::Text(_)) && is_tz_sensitive_target(ty)) =>
            {
                check_assign_literal(id, ty, v)?;
                BoundAssign::Literal(v.clone())
            }
            SqlUpdateExpr::Expr(e) => {
                hint_param(e, ty, params);
                let mut bound = binder.bind_inferring_with_catalog(catalog, e, set, params)?;
                finalize_expr(&mut bound.expr, Some(ty));
                check_assign_expr(id, ty, &mut bound.expr)?;
                BoundAssign::Expr(bound)
            }
        };
        out.push((id, assign));
    }
    let checks = crate::row_bind::bind_checks(def)?;
    let returning = returning
        .map(|items| {
            let mut ret = crate::row_bind::bind_returning(catalog, def, items, params)?;
            finalize_returning(&mut ret);
            Ok::<_, Error>(ret)
        })
        .transpose()?;
    Ok((out, checks, returning))
}

const fn is_tz_sensitive_target(ty: DataType) -> bool {
    matches!(
        ty,
        DataType::Timestamptz | DataType::Array(rizzdb_core::ArrayElemType::Timestamptz)
    )
}

fn check_assign_literal(col_id: rizzdb_core::ColumnId, target: DataType, v: &Value) -> Result<()> {
    if *v == Value::Null || target.admits(v) {
        return Ok(());
    }
    if let Some(from) = DataType::of_literal(v)
        && DataType::can_coerce(from, target, rizzdb_core::CoercionContext::Assignment)
    {
        return Ok(());
    }
    Err(Error::TypeMismatch { column: col_id })
}

fn check_assign_expr(
    col_id: rizzdb_core::ColumnId,
    target: DataType,
    expr: &mut TypedExpr,
) -> Result<()> {
    if matches!(expr, TypedExpr::Literal(Value::Null, _)) {
        return Ok(());
    }
    if let TypedExpr::Literal(Value::Text(s), _) = expr
        && target != DataType::Text
    {
        let parsed = target.parse_assignment_value(s)?;
        if is_tz_sensitive_target(target) {
            let inner = core::mem::replace(expr, TypedExpr::Literal(Value::Null, ExprType::Null));
            *expr = TypedExpr::Cast {
                expr: Box::new(inner),
                target: rizzdb_core::CastTarget::scalar(target),
            };
        } else {
            *expr = TypedExpr::Literal(parsed, ExprType::Known(target));
        }
        return Ok(());
    }
    if let Some(from) = expr.data_type()
        && !DataType::can_coerce(from, target, rizzdb_core::CoercionContext::Assignment)
    {
        return Err(Error::TypeMismatch { column: col_id });
    }
    Ok(())
}

fn finalize_returning(ret: &mut crate::row_bind::BoundReturning) {
    for item in &mut ret.items {
        if let crate::row_bind::ReturningItem::Expr(e) = item {
            finalize_expr(&mut e.expr, None);
        }
    }
}

/// A bare parameter assigned to a column of type `ty` takes that type when nothing else
/// typed it, as PostgreSQL infers it.
fn hint_param(e: &crate::parser::SqlExpr, ty: DataType, params: &mut [Option<DataType>]) {
    if let crate::parser::SqlExpr::Param(n) = e
        && let Some(p) = n.checked_sub(1).and_then(|i| params.get_mut(i))
    {
        p.get_or_insert(ty);
    }
}

/// The column default `sql`, bound as a constant.
fn bind_default(sql: &str) -> Result<crate::row_bind::BoundRowExpr> {
    crate::row_bind::BoundRowExpr::bind(
        &crate::parser::parse_sql_expr(sql)?,
        crate::row_bind::RowScope::Constant,
        crate::row_bind::RowClause {
            place: "in DEFAULT expression",
            params: false,
            subqueries: false,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bind_insert(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    columns: Option<&[String]>,
    overriding: Option<crate::parser::OverridingKind>,
    source: &crate::parser::InsertSource,
    on_conflict: Option<&crate::parser::OnConflictClause>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    use crate::parser::{InsertSource, InsertValue, SqlExpr};
    let table_id = resolve_writable_table_id(catalog, table)?;
    let def = catalog.table_def(table_id)?;
    let slots: Vec<rizzdb_core::ColumnId> = match columns {
        None => def.live_columns().map(|(id, _)| id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                        message: format!("column {name:?} specified more than once in INSERT"),
                    });
                }
                ids.push(id);
            }
            ids
        }
    };
    let mut params = alloc_param_slots(parsed.param_count, param_hints)?;
    let values_clause = crate::row_bind::RowClause {
        place: "in VALUES expression",
        params: true,
        subqueries: true,
    };
    let constant = crate::row_bind::RowBinder::new(crate::row_bind::RowScope::Constant)?;
    let bind_all = |params: &mut Vec<Option<DataType>>| -> Result<Option<_>> {
        let source = match source {
            InsertSource::Values(rows) => {
                if let Some(first) = rows.first() {
                    let expected_len = first.len();
                    if rows.iter().any(|r| r.len() != expected_len) {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: "VALUES lists must all be the same length".to_owned(),
                        });
                    }
                }
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    if row.len() > slots.len() || (columns.is_some() && row.len() != slots.len()) {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "INSERT expected {} values, got {}",
                                slots.len(),
                                row.len()
                            ),
                        });
                    }
                    let mut vals = Vec::with_capacity(row.len());
                    for (v, id) in row.iter().zip(&slots) {
                        let ty = def.columns[id.index()].data_type;
                        vals.push(match v {
                            InsertValue::Default => BoundAssign::Default(None),
                            InsertValue::DecimalText(text) => {
                                let v = match ty.parse_decimal_literal(text)? {
                                    Some(v) => v,
                                    None => finite_float(text)?.coerce_numeric_literal(ty)?,
                                };
                                check_assign_literal(*id, ty, &v)?;
                                BoundAssign::Literal(v)
                            }
                            InsertValue::Expr(SqlExpr::Literal(Value::Text(text)))
                                if ty != DataType::Text && !is_tz_sensitive_target(ty) =>
                            {
                                BoundAssign::Literal(ty.parse_assignment_value(text)?)
                            }
                            // A literal the column takes as it is: nothing to bind or coerce.
                            InsertValue::Expr(SqlExpr::Literal(v))
                                if matches!(v, Value::Null) || ty.admits(v) =>
                            {
                                BoundAssign::Literal(v.clone())
                            }
                            InsertValue::Expr(e) => {
                                hint_param(e, ty, params);
                                let mut bound = constant.bind_inferring_with_catalog(
                                    catalog,
                                    e,
                                    values_clause,
                                    params,
                                )?;
                                finalize_expr(&mut bound.expr, Some(ty));
                                check_assign_expr(*id, ty, &mut bound.expr)?;
                                BoundAssign::Expr(bound)
                            }
                        });
                    }
                    out.push(vals);
                }
                BoundInsertSource::Values(out)
            }
            InsertSource::Select(sel) => {
                let target_types: Vec<DataType> = slots
                    .iter()
                    .map(|cid| def.columns[cid.index()].data_type)
                    .collect();
                crate::describe::hint_select_ast_params(sel, &target_types, params);
                let mut bound = bind_and_coerce_select(catalog, sel, BindMode::Strict, params)?;
                let got_cols = bound.output_schema.len();
                if got_cols > slots.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "INSERT has more expressions than target columns (expected {}, got {got_cols})",
                            slots.len()
                        ),
                    });
                }
                if columns.is_some() && got_cols < slots.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "INSERT has more target columns than expressions (expected {}, got {got_cols})",
                            slots.len()
                        ),
                    });
                }
                hint_select_insert_params(&mut bound, &slots, &def, params);
                finalize_select(&mut bound);
                BoundInsertSource::Select(Box::new(bound))
            }
        };
        let conflict = on_conflict
            .map(|oc| bind_on_conflict(catalog, &def, oc, params))
            .transpose()?;
        let returning = returning
            .map(|items| {
                let mut ret = crate::row_bind::bind_returning(catalog, &def, items, params)?;
                finalize_returning(&mut ret);
                Ok::<_, Error>(ret)
            })
            .transpose()?;
        Ok(Some((source, conflict, returning)))
    };
    let Some(mut bound) = bind_all(&mut params)? else {
        return Ok(BoundStatement::Other(parsed.kind()));
    };
    if !params.is_empty() {
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        let Some(again) = bind_all(&mut params)? else {
            return Ok(BoundStatement::Other(parsed.kind()));
        };
        bound = again;
    }
    let (mut source, on_conflict, returning) = bound;
    if let BoundInsertSource::Select(sel) = &mut source {
        if sel.output_schema.len() <= slots.len() {
            for (i, &col_id) in slots.iter().take(sel.output_schema.len()).enumerate() {
                let target_ty = def.columns[col_id.index()].data_type;
                if all_branches_untyped_insert_literal(sel, i) {
                    coerce_insert_select_col(sel, i, target_ty)?;
                    continue;
                }
                let src_ty = sel.output_schema[i].1;
                if !DataType::can_coerce(
                    src_ty,
                    target_ty,
                    rizzdb_core::CoercionContext::Assignment,
                ) {
                    return Err(Error::TypeMismatch { column: col_id });
                }
            }
        }
        check_final_types(sel)?;
    }
    let defaults = def
        .constraints
        .default_exprs
        .iter()
        .filter(|(id, _)| !def.is_dropped(**id))
        .map(|(id, sql)| Ok((*id, sql.clone(), bind_default(sql)?)))
        .collect::<Result<_>>()?;
    Ok(BoundStatement::Insert(Box::new(BoundInsert {
        table: table_id,
        checks: crate::row_bind::bind_checks(&def)?,
        def,
        slots,
        overriding,
        overridden_slots: Vec::new(),
        source,
        defaults,
        on_conflict,
        returning,
        params: params
            .into_iter()
            .map(|p| p.unwrap_or(DataType::Text))
            .collect(),
    })))
}

fn bind_on_conflict(
    catalog: &impl CatalogLookup,
    def: &rizzdb_core::TableDef,
    oc: &crate::parser::OnConflictClause,
    params: &mut [Option<DataType>],
) -> Result<BoundOnConflict> {
    use crate::parser::{ConflictAction, SqlExpr, SqlUpdateExpr};
    use crate::row_bind::{RowBinder, RowClause, RowScope};
    let target = match &oc.target_columns {
        None => None,
        Some(cols) => {
            if cols.is_empty() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "ON CONFLICT column list cannot be empty".to_owned(),
                });
            }
            let mut ids = Vec::with_capacity(cols.len());
            for name in cols {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                        message: format!(
                            "column {name:?} specified more than once in ON CONFLICT target"
                        ),
                    });
                }
                ids.push(id);
            }
            ids.sort();
            Some(ids)
        }
    };
    let ConflictAction::DoUpdate {
        assignments,
        filter,
    } = &oc.action
    else {
        return Ok(BoundOnConflict {
            target,
            update: None,
        });
    };
    let binder = RowBinder::new(RowScope::Conflict(def))?;
    let set = RowClause {
        place: "in ON CONFLICT DO UPDATE SET",
        params: true,
        subqueries: true,
    };
    let mut out: Vec<(rizzdb_core::ColumnId, BoundAssign)> = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let id = def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        if out.iter().any(|(prev, _)| *prev == id) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "column {name:?} assigned more than once in ON CONFLICT DO UPDATE"
                ),
            });
        }
        let ty = def.columns[id.index()].data_type;
        let assign = match expr {
            SqlUpdateExpr::Default => {
                BoundAssign::Default(match def.constraints.default_exprs.get(&id) {
                    Some(sql) => Some((sql.clone(), bind_default(sql)?)),
                    None => None,
                })
            }
            SqlUpdateExpr::DecimalLiteral(text) => {
                let v = match ty.parse_decimal_literal(text)? {
                    Some(v) => v,
                    None => finite_float(text)?.coerce_numeric_literal(ty)?,
                };
                check_assign_literal(id, ty, &v)?;
                BoundAssign::Literal(v)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(Value::Text(text)))
                if ty != DataType::Text && !is_tz_sensitive_target(ty) =>
            {
                BoundAssign::Literal(ty.parse_assignment_value(text)?)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(v))
                if !(matches!(v, Value::Text(_)) && is_tz_sensitive_target(ty)) =>
            {
                check_assign_literal(id, ty, v)?;
                BoundAssign::Literal(v.clone())
            }
            SqlUpdateExpr::Expr(e) => {
                hint_param(e, ty, params);
                let mut bound = binder.bind_inferring_with_catalog(catalog, e, set, params)?;
                finalize_expr(&mut bound.expr, Some(ty));
                check_assign_expr(id, ty, &mut bound.expr)?;
                BoundAssign::Expr(bound)
            }
        };
        out.push((id, assign));
    }
    let filter = filter
        .as_ref()
        .map(|f| {
            hint_param(f, DataType::Bool, params);
            let mut bound = binder.bind_inferring_with_catalog(
                catalog,
                f,
                RowClause {
                    place: "in ON CONFLICT WHERE",
                    params: true,
                    subqueries: true,
                },
                params,
            )?;
            if let ExprType::Known(dt) = bound.expr.expr_type()
                && dt != DataType::Bool
            {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    message: format!(
                        "ON CONFLICT WHERE condition must be boolean, found {:?}",
                        Some(dt)
                    ),
                });
            }
            finalize_expr(&mut bound.expr, Some(DataType::Bool));
            Ok::<_, Error>(bound)
        })
        .transpose()?;
    Ok(BoundOnConflict {
        target,
        update: Some((out, filter)),
    })
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn hint_select_insert_params(
    bs: &mut BoundSelect,
    slots: &[rizzdb_core::ColumnId],
    def: &rizzdb_core::TableDef,
    params: &mut [Option<DataType>],
) {
    for (i, &col_id) in slots.iter().take(bs.projections.len()).enumerate() {
        let target_ty = def.columns[col_id.index()].data_type;
        if let TypedExpr::Param { index, ty } = &mut bs.projections[i].expr {
            if *index > 0
                && let Some(slot) = params.get_mut(*index - 1)
                && slot.is_none()
            {
                *slot = Some(target_ty);
            }
            if *ty == ExprType::Unknown {
                *ty = ExprType::Known(target_ty);
                bs.projections[i].data_type = target_ty;
                if let Some((_, dt)) = bs.output_schema.get_mut(i) {
                    *dt = target_ty;
                }
            }
        }
    }
    for ub in &mut bs.unions {
        hint_select_insert_params(&mut ub.select, slots, def, params);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn all_branches_untyped_insert_literal(bs: &BoundSelect, col_idx: usize) -> bool {
    let here = bs
        .projections
        .get(col_idx)
        .is_some_and(|p| matches!(p.expr, TypedExpr::Literal(Value::Null | Value::Text(_), _)));
    here && bs
        .unions
        .iter()
        .all(|ub| all_branches_untyped_insert_literal(&ub.select, col_idx))
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn coerce_insert_select_col(
    bs: &mut BoundSelect,
    col_idx: usize,
    target_ty: DataType,
) -> Result<()> {
    if let Some(proj) = bs.projections.get_mut(col_idx) {
        if matches!(proj.expr, TypedExpr::Literal(Value::Null, _)) {
            proj.expr = TypedExpr::Literal(Value::Null, ExprType::Known(target_ty));
            proj.data_type = target_ty;
        } else if let TypedExpr::Literal(Value::Text(s), _) = &proj.expr
            && target_ty != DataType::Text
        {
            let parsed = target_ty.parse_assignment_value(s)?;
            if is_tz_sensitive_target(target_ty) {
                let inner = core::mem::replace(
                    &mut proj.expr,
                    TypedExpr::Literal(Value::Null, ExprType::Null),
                );
                proj.expr = TypedExpr::Cast {
                    expr: Box::new(inner),
                    target: rizzdb_core::CastTarget::scalar(target_ty),
                };
            } else {
                proj.expr = TypedExpr::Literal(parsed, ExprType::Known(target_ty));
            }
            proj.data_type = target_ty;
        }
    }
    if let Some((_, dt)) = bs.output_schema.get_mut(col_idx) {
        *dt = target_ty;
    }
    for ub in &mut bs.unions {
        coerce_insert_select_col(&mut ub.select, col_idx, target_ty)?;
    }
    Ok(())
}

/// The float of the decimal literal `text`, which must be finite.
fn finite_float(text: &str) -> Result<Value> {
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
