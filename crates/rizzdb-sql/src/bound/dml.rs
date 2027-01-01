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
/// live column of the table through the statement's `WHERE` (or, for `DELETE ... USING` / `WITH`,
/// a joined query whose output carries `USING` columns, target live columns at `target_slot_base..`,
/// and a trailing `Int64` target `RowId`).
#[derive(Clone, Debug)]
pub struct BoundDelete {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// Target selection query, coerced like a query.
    pub target: BoundSelect,
    /// `Some(base)` for joined `DELETE ... USING` / `WITH`: `target`'s output carries `USING`
    /// columns at `0..base`, target live columns at `base..base + live_count`, and the target's
    /// physical `RowId` (`sequence as i64`) at the final output column.
    pub target_slot_base: Option<usize>,
    /// The `RETURNING` list over each removed row (and `USING` columns when joined).
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A multi-column `UPDATE` sub-SELECT assignment: `SET (c1, c2, ...) = (SELECT x1, x2, ...)`.
#[derive(Clone, Debug)]
pub struct BoundMultiAssign {
    /// Target columns in statement order.
    pub columns: Vec<rizzdb_core::ColumnId>,
    /// Bound sub-SELECT producing one tuple per target row (`depth == 1` outer references index
    /// target live columns on single-table `UPDATE`, or the joined row on `UPDATE ... FROM`).
    pub query: Box<BoundSelect>,
}

/// A bound `UPDATE`: the rows it changes are the rows of [`Self::target`], as for
/// [`BoundDelete`].
#[derive(Clone, Debug)]
pub struct BoundUpdate {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// Target selection query, coerced like a query.
    pub target: BoundSelect,
    /// `Some(base)` for joined `UPDATE ... FROM` / `WITH`: `target`'s output carries `FROM`
    /// columns at `0..base`, target live columns at `base..base + live_count`, and the target's
    /// physical `RowId` (`sequence as i64`) at the final output column.
    pub target_slot_base: Option<usize>,
    /// Each single-column assigned column and its new value, in statement order.
    pub assignments: Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    /// Multi-column sub-SELECT assignments (`SET (c1, c2) = (SELECT ...)`).
    pub multi_assignments: Vec<BoundMultiAssign>,
    /// The table's `CHECK` constraints (name, expression over the new row).
    pub checks: Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    /// The `RETURNING` list over each new row (and `FROM` columns when joined).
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

/// Bound arbiter specification for `INSERT ... ON CONFLICT (keys...) [WHERE pred]` (`docs/internals/indexes-and-segments.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundConflictTarget {
    /// Arbiter key elements (plain columns or compiled `IMMUTABLE` expressions).
    pub keys: Vec<rizzdb_core::IndexKey>,
    /// Optional partial-index arbiter inference predicate (`ON CONFLICT (...) WHERE pred`).
    pub predicate: Option<rizzdb_core::IndexExpr>,
}

/// A bound `ON CONFLICT` clause.
#[derive(Clone, Debug)]
pub struct BoundOnConflict {
    /// The arbiter specification (`None`: untargeted `ON CONFLICT DO NOTHING`, matching any unique
    /// index).
    pub target: Option<BoundConflictTarget>,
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
    /// An expression over a joined `UPDATE ... FROM` row, where depth-0 `SlotId(i)` reads
    /// `inputs[i]` from the joined row.
    JoinedExpr {
        /// Bound expression.
        expr: TypedExpr,
        /// Joined-row slot indices for depth-0 slots `0..inputs.len()`.
        inputs: Vec<usize>,
    },
}

/// Builds the target `SELECT` statement for `DELETE` or `UPDATE`.
///
/// When `extra_from` (`FROM`/`USING`) is present, places `extra_from` first and appends
/// `CROSS JOIN target_table` at the end so `FROM`/`USING` `ON` clauses cannot reference the target
/// table, `NATURAL JOIN` in `FROM`/`USING` never matches target columns, and `RIGHT`/`FULL` joins
/// in `FROM`/`USING` never NULL-supply the target table (matching PostgreSQL `analyze.c`).
fn target_select(
    ctes: &[crate::parser::CteDef],
    recursive: bool,
    table: &str,
    alias: Option<&str>,
    extra_from: Option<&(crate::parser::TableRef, Vec<crate::parser::JoinClause>)>,
    filter: Option<&crate::parser::SqlExpr>,
) -> crate::parser::SelectStmt {
    let target_ref = crate::parser::TableRef {
        name: table.to_owned(),
        alias: alias.map(str::to_owned),
        subquery: None,
        table_func: None,
        with_ordinality: false,
        column_aliases: Vec::new(),
        name_span: None,
        // DML AST nodes carry only the flattened target string; keep dot-based stripping until
        // catalog keys encode schema separation natively.
        is_schema_qualified: table.contains('.'),
        lateral: false,
    };
    let (from, joins) = match extra_from {
        Some((first, extra_joins)) => {
            let mut all_joins = extra_joins.clone();
            all_joins.push(crate::parser::JoinClause {
                kind: crate::JoinKind::Inner,
                natural: false,
                using: Vec::new(),
                table: target_ref,
                on: None,
            });
            (Some(first.clone()), all_joins)
        }
        None => (Some(target_ref), Vec::new()),
    };
    crate::parser::SelectStmt {
        ctes: ctes.to_vec(),
        recursive,
        distinct: false,
        distinct_on: Vec::new(),
        items: vec![crate::parser::SelectItem::Wildcard(None)],
        from,
        joins,
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        windows: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        fetch_with_ties: false,
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

fn bind_dml_target_select(
    catalog: &impl CatalogLookup,
    select: &crate::parser::SelectStmt,
    table: &str,
    alias: Option<&str>,
    has_extra_from: bool,
    params: &mut [Option<DataType>],
) -> Result<BoundSelect> {
    let mut binder = crate::ir::SqlBinder::new(catalog, BindMode::Strict);
    if has_extra_from {
        let qual = alias.unwrap_or_else(|| table.rsplit_once('.').map_or(table, |(_, b)| b));
        binder = binder.with_dml_target_qualifier(qual.to_owned());
    }
    binder.bind_select(select, params)
}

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

/// Attaches `emit_row_id = true` to the target table relation in `target` and rebuilds its
/// projections/output schema to expose all joined input columns (`0..joined_width`) followed by
/// the target's physical `RowId` (`sequence as i64`) at `joined_width`.
fn attach_target_row_id(target: &mut BoundSelect, has_extra_from: bool) -> Result<()> {
    let joined_width = target.input_scope.entries.len();
    let target_from = if has_extra_from {
        target.joins.last_mut().map(|j| &mut j.right)
    } else {
        target.from.as_mut()
    };
    let Some(BoundFrom::Table { emit_row_id, .. }) = target_from else {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "DML target must be a base table".to_owned(),
        });
    };
    *emit_row_id = true;
    target.rebuild_input_scope_from_relations();
    debug_assert_eq!(target.input_scope.entries.len(), joined_width + 1);
    let scope_id = target.input_scope.scope_id;
    let mut projections = Vec::with_capacity(joined_width + 1);
    let mut output_schema = Vec::with_capacity(joined_width + 1);
    for (idx, entry) in target.input_scope.entries.iter().enumerate() {
        let dt = entry.binding.data_type;
        let name = entry.name.clone();
        projections.push(crate::ir::BoundProjection {
            name: name.clone(),
            expr: TypedExpr::Column(crate::ir::ColumnBinding {
                scope: scope_id,
                slot: crate::ir::SlotId(idx),
                depth: 0,
                data_type: dt,
            }),
            data_type: dt,
        });
        output_schema.push((name, dt));
    }
    target.projections = projections;
    target.output_schema = output_schema;
    target.wildcard = false;
    Ok(())
}

/// Prepends any non-shadowed outer `WITH` CTEs onto `sub` so standalone subquery planning inside
/// `SET` / `RETURNING` can resolve top-level `WITH` CTEs even after `target` finishes running.
fn attach_outer_ctes_to_select(sub: &mut BoundSelect, outer_ctes: &[crate::ir::BoundCte]) {
    if outer_ctes.is_empty() {
        return;
    }
    let mut prefix = Vec::new();
    for cte in outer_ctes {
        if !sub
            .ctes
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&cte.name))
        {
            prefix.push(cte.clone());
        }
    }
    if !prefix.is_empty() {
        prefix.append(&mut sub.ctes);
        sub.ctes = prefix;
    }
}

/// Walks `expr` and attaches `outer_ctes` to any top-level subqueries it contains.
// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn attach_outer_ctes_to_expr(expr: &mut TypedExpr, outer_ctes: &[crate::ir::BoundCte]) {
    if outer_ctes.is_empty() {
        return;
    }
    match expr {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            attach_outer_ctes_to_select(subquery, outer_ctes);
        }
        TypedExpr::InSubquery {
            expr: lhs,
            subquery,
            ..
        } => {
            attach_outer_ctes_to_expr(lhs, outer_ctes);
            attach_outer_ctes_to_select(subquery, outer_ctes);
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            for e in exprs {
                attach_outer_ctes_to_expr(e, outer_ctes);
            }
            attach_outer_ctes_to_select(subquery, outer_ctes);
        }
        _ => expr.for_each_child_mut(|c| attach_outer_ctes_to_expr(c, outer_ctes)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bind_delete(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    ctes: &[crate::parser::CteDef],
    recursive: bool,
    table: &str,
    alias: Option<&str>,
    using: Option<&(crate::parser::TableRef, Vec<crate::parser::JoinClause>)>,
    filter: Option<&crate::parser::SqlExpr>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    let table_id = resolve_writable_table_id(catalog, table)?;
    let def = catalog.table_def(table_id)?;
    let is_joined = using.is_some() || !ctes.is_empty();
    let select = target_select(ctes, recursive, table, alias, using, filter);
    let mut params = alloc_param_slots(parsed.param_count, param_hints)?;
    let live_count = def.live_columns().count();

    let bind_all = |params: &mut Vec<Option<DataType>>| -> Result<(
        BoundSelect,
        Option<usize>,
        Option<crate::row_bind::BoundReturning>,
    )> {
        if !is_joined {
            let ret = returning
                .map(|items| {
                    let mut r = crate::row_bind::bind_returning_with_alias(
                        catalog, &def, alias, items, params,
                    )?;
                    finalize_returning(&mut r);
                    Ok::<_, Error>(r)
                })
                .transpose()?;
            let target = bind_and_coerce_select(catalog, &select, BindMode::Strict, params)?;
            return Ok((target, None, ret));
        }
        let mut target =
            bind_dml_target_select(catalog, &select, table, alias, using.is_some(), params)?;
        let target_base = target.input_scope.entries.len().saturating_sub(live_count);
        let mut scope = target.input_scope.clone();
        let ret = returning
            .map(|items| {
                let mut r = crate::row_bind::bind_joined_returning(
                    catalog,
                    &mut scope,
                    &target.ctes,
                    target_base,
                    items,
                    params,
                )?;
                for item in &mut r.items {
                    if let crate::row_bind::ReturningItem::JoinedExpr { expr, .. } = item {
                        attach_outer_ctes_to_expr(expr, &target.ctes);
                    }
                }
                finalize_returning(&mut r);
                Ok::<_, Error>(r)
            })
            .transpose()?;
        attach_target_row_id(&mut target, using.is_some())?;
        Ok((target, Some(target_base), ret))
    };

    let mut bound = bind_all(&mut params)?;
    if !params.is_empty() {
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        bound = bind_all(&mut params)?;
    }
    let (mut target, target_slot_base, returning) = bound;
    finalize_select(&mut target);
    check_final_types(&target)?;
    let params = params
        .into_iter()
        .map(|p| p.unwrap_or(DataType::Text))
        .collect();
    Ok(BoundStatement::Delete(Box::new(BoundDelete {
        table: table_id,
        def,
        target,
        target_slot_base,
        returning,
        params,
    })))
}

/// What [`bind_update`] binds over the row or joined row.
type UpdateClauses = (
    Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    Vec<BoundMultiAssign>,
    Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    Option<crate::row_bind::BoundReturning>,
);

#[allow(clippy::too_many_arguments)]
pub(super) fn bind_update(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    ctes: &[crate::parser::CteDef],
    recursive: bool,
    table: &str,
    alias: Option<&str>,
    assignments: &[crate::parser::SqlUpdateAssignment],
    from: Option<&(crate::parser::TableRef, Vec<crate::parser::JoinClause>)>,
    filter: Option<&crate::parser::SqlExpr>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    let table_id = resolve_writable_table_id(catalog, table)?;
    let def = catalog.table_def(table_id)?;
    let is_joined = from.is_some() || !ctes.is_empty();
    let select = target_select(ctes, recursive, table, alias, from, filter);
    let mut params = alloc_param_slots(parsed.param_count, param_hints)?;
    let live_count = def.live_columns().count();

    let bind_all = |params: &mut Vec<Option<DataType>>| -> Result<(BoundSelect, Option<usize>, UpdateClauses)> {
        if !is_joined {
            let clauses =
                update_clauses_single(catalog, &def, alias, assignments, returning, params)?;
            let target = bind_and_coerce_select(catalog, &select, BindMode::Strict, params)?;
            return Ok((target, None, clauses));
        }
        let mut target =
            bind_dml_target_select(catalog, &select, table, alias, from.is_some(), params)?;
        let target_base = target.input_scope.entries.len().saturating_sub(live_count);
        let mut scope = target.input_scope.clone();
        let clauses = update_clauses_joined(
            catalog,
            &def,
            &mut scope,
            &target.ctes,
            target_base,
            assignments,
            returning,
            params,
        )?;
        attach_target_row_id(&mut target, from.is_some())?;
        Ok((target, Some(target_base), clauses))
    };

    let mut bound = bind_all(&mut params)?;
    if !params.is_empty() {
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        bound = bind_all(&mut params)?;
    }
    let (mut target, target_slot_base, (assignments, mut multi_assignments, checks, returning)) =
        bound;
    finalize_select(&mut target);
    check_final_types(&target)?;
    for ma in &mut multi_assignments {
        coerce_bound_query_to_target_columns(&mut ma.query, &ma.columns, &def, catalog)?;
    }
    let params = params
        .into_iter()
        .map(|p| p.unwrap_or(DataType::Text))
        .collect();
    Ok(BoundStatement::Update(Box::new(BoundUpdate {
        table: table_id,
        def,
        target,
        target_slot_base,
        assignments,
        multi_assignments,
        checks,
        returning,
        params,
    })))
}

fn resolve_target_col(
    def: &rizzdb_core::TableDef,
    name: &str,
    assigned_ids: &mut Vec<rizzdb_core::ColumnId>,
) -> Result<rizzdb_core::ColumnId> {
    let id = def
        .live_column_named(name)
        .ok_or_else(|| Error::UnknownColumnName {
            name: name.to_owned(),
        })?;
    if assigned_ids.contains(&id) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("column {name:?} assigned more than once in UPDATE"),
        });
    }
    assigned_ids.push(id);
    Ok(id)
}

fn bind_multi_subquery<C: CatalogLookup>(
    catalog: &C,
    def: &rizzdb_core::TableDef,
    scope: &mut crate::ir::BindScope,
    outer_ctes: &[crate::ir::BoundCte],
    col_ids: Vec<rizzdb_core::ColumnId>,
    query: &crate::parser::SelectStmt,
    params: &mut [Option<DataType>],
) -> Result<BoundMultiAssign> {
    let bound_q = bind_query_for_target_columns(
        def,
        &col_ids,
        query,
        params,
        |sel, params| {
            let mut binder = crate::ir::SqlBinder::new(catalog, BindMode::Strict);
            binder.install_outer_ctes(outer_ctes);
            let mut bound = binder.bind_subselect_lent(sel, scope, params)?;
            attach_outer_ctes_to_select(&mut bound, outer_ctes);
            Ok(bound)
        },
        |got_cols, expected| {
            if got_cols != expected {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!(
                        "number of columns ({expected}) does not match number of values ({got_cols})"
                    ),
                });
            }
            Ok(())
        },
    )?;
    Ok(BoundMultiAssign {
        columns: col_ids,
        query: Box::new(bound_q),
    })
}

fn update_clauses_single(
    catalog: &impl CatalogLookup,
    def: &rizzdb_core::TableDef,
    alias: Option<&str>,
    assignments: &[crate::parser::SqlUpdateAssignment],
    returning: Option<&[crate::parser::SelectItem]>,
    params: &mut [Option<DataType>],
) -> Result<UpdateClauses> {
    use crate::parser::{SqlExpr, SqlUpdateAssignment, SqlUpdateExpr};
    use crate::row_bind::{RowBinder, RowClause, RowScope};
    let scope_kind = match alias {
        Some(a) => RowScope::TableWithAlias(def, a),
        None => RowScope::Table(def),
    };
    let binder = RowBinder::new(scope_kind)?;
    let qual = alias
        .map(str::to_owned)
        .unwrap_or_else(|| rizzdb_core::split_schema_name(&def.name).1.to_owned());
    let mut sub_scope = crate::ir::BindScope::from_table_def(crate::ir::ScopeId(0), qual, def);
    let set = RowClause {
        place: "in UPDATE SET expression",
        params: true,
        subqueries: true,
    };
    let mut assigned_ids: Vec<rizzdb_core::ColumnId> = Vec::new();
    let mut out: Vec<(rizzdb_core::ColumnId, BoundAssign)> = Vec::with_capacity(assignments.len());
    let mut multi_out: Vec<BoundMultiAssign> = Vec::new();

    let bind_single = |id: rizzdb_core::ColumnId,
                       expr: &SqlUpdateExpr,
                       params: &mut [Option<DataType>]|
     -> Result<BoundAssign> {
        let ty = def.columns[id.index()].data_type;
        Ok(match expr {
            SqlUpdateExpr::Default => {
                BoundAssign::Default(match def.constraints.default_exprs.get(&id) {
                    Some(sql) => Some((sql.clone(), bind_default(catalog, sql)?)),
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
                BoundAssign::Literal(parse_assignment_value_with_catalog(ty, text, catalog)?)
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
                check_assign_expr(id, ty, &mut bound.expr, catalog)?;
                BoundAssign::Expr(bound)
            }
        })
    };

    for item in assignments {
        match item {
            SqlUpdateAssignment::Single(name, expr) => {
                let id = resolve_target_col(def, name, &mut assigned_ids)?;
                let assign = bind_single(id, expr, params)?;
                out.push((id, assign));
            }
            SqlUpdateAssignment::MultiExpr { columns, values } => {
                if columns.len() != values.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "number of columns ({}) does not match number of values ({})",
                            columns.len(),
                            values.len()
                        ),
                    });
                }
                for (name, expr) in columns.iter().zip(values) {
                    let id = resolve_target_col(def, name, &mut assigned_ids)?;
                    let assign = bind_single(id, expr, params)?;
                    out.push((id, assign));
                }
            }
            SqlUpdateAssignment::MultiSubquery { columns, query } => {
                let mut col_ids = Vec::with_capacity(columns.len());
                for name in columns {
                    col_ids.push(resolve_target_col(def, name, &mut assigned_ids)?);
                }
                multi_out.push(bind_multi_subquery(
                    catalog,
                    def,
                    &mut sub_scope,
                    &[],
                    col_ids,
                    query,
                    params,
                )?);
            }
        }
    }
    let checks = crate::row_bind::bind_checks_with_catalog(catalog, def)?;
    let returning = returning
        .map(|items| {
            let mut ret =
                crate::row_bind::bind_returning_with_alias(catalog, def, alias, items, params)?;
            finalize_returning(&mut ret);
            Ok::<_, Error>(ret)
        })
        .transpose()?;
    Ok((out, multi_out, checks, returning))
}

#[allow(clippy::too_many_arguments)]
fn update_clauses_joined(
    catalog: &impl CatalogLookup,
    def: &rizzdb_core::TableDef,
    scope: &mut crate::ir::BindScope,
    ctes: &[crate::ir::BoundCte],
    target_base: usize,
    assignments: &[crate::parser::SqlUpdateAssignment],
    returning: Option<&[crate::parser::SelectItem]>,
    params: &mut [Option<DataType>],
) -> Result<UpdateClauses> {
    use crate::parser::{SqlExpr, SqlUpdateAssignment, SqlUpdateExpr};
    use crate::row_bind::RowClause;
    let set = RowClause {
        place: "in UPDATE SET expression",
        params: true,
        subqueries: true,
    };
    let mut assigned_ids: Vec<rizzdb_core::ColumnId> = Vec::new();
    let mut out: Vec<(rizzdb_core::ColumnId, BoundAssign)> = Vec::with_capacity(assignments.len());
    let mut multi_out: Vec<BoundMultiAssign> = Vec::new();

    let bind_single = |id: rizzdb_core::ColumnId,
                       expr: &SqlUpdateExpr,
                       scope: &mut crate::ir::BindScope,
                       params: &mut [Option<DataType>]|
     -> Result<BoundAssign> {
        let ty = def.columns[id.index()].data_type;
        Ok(match expr {
            SqlUpdateExpr::Default => {
                BoundAssign::Default(match def.constraints.default_exprs.get(&id) {
                    Some(sql) => Some((sql.clone(), bind_default(catalog, sql)?)),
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
                BoundAssign::Literal(parse_assignment_value_with_catalog(ty, text, catalog)?)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(v))
                if !(matches!(v, Value::Text(_)) && is_tz_sensitive_target(ty)) =>
            {
                check_assign_literal(id, ty, v)?;
                BoundAssign::Literal(v.clone())
            }
            SqlUpdateExpr::Expr(e) => {
                hint_param(e, ty, params);
                let (mut bound_expr, inputs) =
                    crate::row_bind::bind_joined_expr(catalog, scope, ctes, e, set, params)?;
                attach_outer_ctes_to_expr(&mut bound_expr, ctes);
                finalize_expr(&mut bound_expr, Some(ty));
                check_assign_expr(id, ty, &mut bound_expr, catalog)?;
                BoundAssign::JoinedExpr {
                    expr: bound_expr,
                    inputs,
                }
            }
        })
    };

    for item in assignments {
        match item {
            SqlUpdateAssignment::Single(name, expr) => {
                let id = resolve_target_col(def, name, &mut assigned_ids)?;
                let assign = bind_single(id, expr, scope, params)?;
                out.push((id, assign));
            }
            SqlUpdateAssignment::MultiExpr { columns, values } => {
                if columns.len() != values.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "number of columns ({}) does not match number of values ({})",
                            columns.len(),
                            values.len()
                        ),
                    });
                }
                for (name, expr) in columns.iter().zip(values) {
                    let id = resolve_target_col(def, name, &mut assigned_ids)?;
                    let assign = bind_single(id, expr, scope, params)?;
                    out.push((id, assign));
                }
            }
            SqlUpdateAssignment::MultiSubquery { columns, query } => {
                let mut col_ids = Vec::with_capacity(columns.len());
                for name in columns {
                    col_ids.push(resolve_target_col(def, name, &mut assigned_ids)?);
                }
                multi_out.push(bind_multi_subquery(
                    catalog, def, scope, ctes, col_ids, query, params,
                )?);
            }
        }
    }
    let checks = crate::row_bind::bind_checks_with_catalog(catalog, def)?;
    let returning = returning
        .map(|items| {
            let mut ret = crate::row_bind::bind_joined_returning(
                catalog,
                scope,
                ctes,
                target_base,
                items,
                params,
            )?;
            for item in &mut ret.items {
                if let crate::row_bind::ReturningItem::JoinedExpr { expr, .. } = item {
                    attach_outer_ctes_to_expr(expr, ctes);
                }
            }
            finalize_returning(&mut ret);
            Ok::<_, Error>(ret)
        })
        .transpose()?;
    Ok((out, multi_out, checks, returning))
}

const fn is_tz_sensitive_target(ty: DataType) -> bool {
    matches!(
        ty,
        DataType::Timestamptz | DataType::Array(rizzdb_core::ArrayElemType::Timestamptz)
    )
}

fn parse_assignment_value_with_catalog(
    target: DataType,
    text: &str,
    catalog: &impl CatalogLookup,
) -> Result<Value> {
    match target {
        DataType::Enum(id) => {
            let def = catalog.enum_def(id).ok_or_else(|| Error::InvalidValue {
                message: format!("unknown enum type id {}", id.get()),
            })?;
            def.parse_value(text)
        }
        DataType::Array(elem @ rizzdb_core::ArrayElemType::Enum(_)) => Ok(Value::Array(
            rizzdb_core::ArrayVal::parse_pg_text_with_enums(
                elem,
                text,
                &rizzdb_core::TimeZone::UTC,
                &|id| catalog.enum_def(id),
            )?,
        )),
        _ => target.parse_assignment_value(text),
    }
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
    catalog: &impl CatalogLookup,
) -> Result<()> {
    if matches!(expr, TypedExpr::Literal(Value::Null, _)) {
        return Ok(());
    }
    if let TypedExpr::Literal(Value::Text(s), _) = expr
        && target != DataType::Text
    {
        let parsed = parse_assignment_value_with_catalog(target, s, catalog)?;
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
        match item {
            crate::row_bind::ReturningItem::Wildcard => {}
            crate::row_bind::ReturningItem::Expr(e) => finalize_expr(&mut e.expr, None),
            crate::row_bind::ReturningItem::JoinedExpr { expr, .. } => finalize_expr(expr, None),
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
fn bind_default(catalog: &impl CatalogLookup, sql: &str) -> Result<crate::row_bind::BoundRowExpr> {
    crate::row_bind::RowBinder::new(crate::row_bind::RowScope::Constant)?.bind_sql_with_catalog(
        catalog,
        sql,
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
                                BoundAssign::Literal(parse_assignment_value_with_catalog(
                                    ty, text, catalog,
                                )?)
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
                                check_assign_expr(*id, ty, &mut bound.expr, catalog)?;
                                BoundAssign::Expr(bound)
                            }
                        });
                    }
                    out.push(vals);
                }
                BoundInsertSource::Values(out)
            }
            InsertSource::Select(sel) => {
                let bound = bind_query_for_target_columns(
                    &def,
                    &slots,
                    sel,
                    params,
                    |s, p| bind_and_coerce_select(catalog, s, BindMode::Strict, p),
                    |got_cols, expected| {
                        if got_cols > expected {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: format!(
                                    "INSERT has more expressions than target columns (expected {expected}, got {got_cols})"
                                ),
                            });
                        }
                        if columns.is_some() && got_cols < expected {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: format!(
                                    "INSERT has more target columns than expressions (expected {expected}, got {got_cols})"
                                ),
                            });
                        }
                        Ok(())
                    },
                )?;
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
        coerce_bound_query_to_target_columns(sel, &slots, &def, catalog)?;
    }
    let defaults = def
        .constraints
        .default_exprs
        .iter()
        .filter(|(id, _)| !def.is_dropped(**id))
        .map(|(id, sql)| Ok((*id, sql.clone(), bind_default(catalog, sql)?)))
        .collect::<Result<_>>()?;
    Ok(BoundStatement::Insert(Box::new(BoundInsert {
        table: table_id,
        checks: crate::row_bind::bind_checks_with_catalog(catalog, &def)?,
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
    use crate::parser::{ConflictAction, ConflictTargetItem, SqlExpr, SqlUpdateExpr};
    use crate::row_bind::{RowBinder, RowClause, RowScope};
    let target = match &oc.target_items {
        None => None,
        Some(items) => {
            if items.is_empty() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "ON CONFLICT column list cannot be empty".to_owned(),
                });
            }
            let mut keys: Vec<rizzdb_core::IndexKey> = Vec::with_capacity(items.len());
            for item in items {
                let bound_key = match item {
                    ConflictTargetItem::Column(name) => {
                        let id = def
                            .live_column_named(name)
                            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                        rizzdb_core::IndexKey::Column(id)
                    }
                    ConflictTargetItem::Expr(expr) => {
                        crate::index_bind::bind_sql_index_key(catalog, def, expr)?
                    }
                };
                if let rizzdb_core::IndexKey::Column(cid) = &bound_key
                    && keys.iter().any(|k| k.as_column() == Some(*cid))
                {
                    let col_name = &def.columns[cid.index()].name;
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                        message: format!(
                            "column {col_name:?} specified more than once in ON CONFLICT target"
                        ),
                    });
                }
                keys.push(bound_key);
            }
            let predicate = match &oc.target_predicate {
                Some(pred_expr) => Some(crate::index_bind::bind_sql_index_predicate(
                    catalog, def, pred_expr,
                )?),
                None => None,
            };
            Some(BoundConflictTarget { keys, predicate })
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
                    Some(sql) => Some((sql.clone(), bind_default(catalog, sql)?)),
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
                BoundAssign::Literal(parse_assignment_value_with_catalog(ty, text, catalog)?)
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
                check_assign_expr(id, ty, &mut bound.expr, catalog)?;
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

/// Shared target-column query binder for `INSERT ... SELECT` and
/// `UPDATE ... SET (c1, c2, ...) = (SELECT ...)`: propagates target column types into `$n`
/// parameters across all `UNION`/`VALUES` branches before binding, runs `bind_fn`, validates
/// output arity, and propagates remaining untyped projection parameter slots across all branches.
fn bind_query_for_target_columns<F, V>(
    def: &rizzdb_core::TableDef,
    target_cols: &[rizzdb_core::ColumnId],
    query: &crate::parser::SelectStmt,
    params: &mut [Option<DataType>],
    bind_fn: F,
    validate_arity: V,
) -> Result<BoundSelect>
where
    F: FnOnce(&crate::parser::SelectStmt, &mut [Option<DataType>]) -> Result<BoundSelect>,
    V: FnOnce(usize, usize) -> Result<()>,
{
    let target_types: Vec<DataType> = target_cols
        .iter()
        .map(|cid| def.columns[cid.index()].data_type)
        .collect();
    crate::describe::hint_select_ast_params(query, &target_types, params);
    let mut bound = bind_fn(query, params)?;
    validate_arity(bound.output_schema.len(), target_cols.len())?;
    hint_target_select_params(&mut bound, target_cols, def, params);
    Ok(bound)
}

/// Shared post-parameter-resolution coercion and assignment type validation for both
/// `INSERT ... SELECT` and `UPDATE ... SET (c1, c2, ...) = (SELECT ...)`: finalizes every branch,
/// coerces all-branch untyped string/`NULL` literals to each target column's [`DataType`], and
/// enforces `DataType::can_coerce(output_schema[i], target_ty, Assignment)` across all branches.
fn coerce_bound_query_to_target_columns(
    sel: &mut BoundSelect,
    target_cols: &[rizzdb_core::ColumnId],
    def: &rizzdb_core::TableDef,
    catalog: &impl CatalogLookup,
) -> Result<()> {
    finalize_select(sel);
    if sel.output_schema.len() <= target_cols.len() {
        for (i, &col_id) in target_cols.iter().take(sel.output_schema.len()).enumerate() {
            let target_ty = def.columns[col_id.index()].data_type;
            if all_branches_untyped_target_literal(sel, i) {
                coerce_target_select_col(sel, i, target_ty, catalog)?;
                continue;
            }
            let src_ty = sel.output_schema[i].1;
            if !DataType::can_coerce(src_ty, target_ty, rizzdb_core::CoercionContext::Assignment) {
                return Err(Error::TypeMismatch { column: col_id });
            }
        }
    }
    check_final_types(sel)
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn hint_target_select_params(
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
        hint_target_select_params(&mut ub.select, slots, def, params);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn all_branches_untyped_target_literal(bs: &BoundSelect, col_idx: usize) -> bool {
    let here = bs
        .projections
        .get(col_idx)
        .is_some_and(|p| matches!(p.expr, TypedExpr::Literal(Value::Null | Value::Text(_), _)));
    here && bs
        .unions
        .iter()
        .all(|ub| all_branches_untyped_target_literal(&ub.select, col_idx))
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn coerce_target_select_col(
    bs: &mut BoundSelect,
    col_idx: usize,
    target_ty: DataType,
    catalog: &impl CatalogLookup,
) -> Result<()> {
    if let Some(proj) = bs.projections.get_mut(col_idx) {
        if matches!(proj.expr, TypedExpr::Literal(Value::Null, _)) {
            proj.expr = TypedExpr::Literal(Value::Null, ExprType::Known(target_ty));
            proj.data_type = target_ty;
        } else if let TypedExpr::Literal(Value::Text(s), _) = &proj.expr
            && target_ty != DataType::Text
        {
            let parsed = parse_assignment_value_with_catalog(target_ty, s, catalog)?;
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
        coerce_target_select_col(&mut ub.select, col_idx, target_ty, catalog)?;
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
