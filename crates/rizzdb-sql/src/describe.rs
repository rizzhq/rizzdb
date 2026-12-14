//! Statement metadata description (`PreparedSql::describe`) for PostgreSQL Extended Query
//! (`Describe`) and client drivers (`tokio-postgres`, `sqlx`, `psycopg`).

use rizzdb_core::ast::AggFunc;
use rizzdb_core::{DataType, Error, Result, Value};

use crate::CatalogLookup;
use crate::parser::{
    ColRef, ConflictAction, InsertSource, InsertValue, JoinClause, OnConflictClause, OrderItem,
    OrderTarget, SelectItem, SelectStmt, SqlExpr, SqlUpdateExpr, Statement, TableRef,
};

/// Result of describing a prepared SQL statement against the current catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedDescription {
    /// Inferred data type for each positional parameter (`$1..=$N`; `None` if unconstrained).
    pub param_types: Vec<Option<DataType>>,
    /// Output column names and types (`None` for statements that return no rows, e.g. DML/DDL).
    pub columns: Option<Vec<(String, DataType)>>,
}

use crate::BindScope;

/// The type of `r` in `scope` (the first match when it is ambiguous: describing does not
/// report the ambiguity binding does).
fn resolve_type(scope: &BindScope, r: &ColRef) -> Option<DataType> {
    match scope.resolve_local(r) {
        Ok(b) => b.map(|b| b.data_type),
        Err(_) => scope
            .entries
            .iter()
            .find(|e| e.name == r.column)
            .map(|e| e.binding.data_type),
    }
}

/// The namespace of table `name`'s live columns, qualified by `qualifier`.
fn table_scope(reader: &impl CatalogLookup, name: &str, qualifier: String) -> Result<BindScope> {
    let tid = reader.table_id(name)?;
    let def = reader.table_def(tid)?;
    let mut scope = BindScope::new(crate::ScopeId(0));
    scope.push_item(Some(qualifier), &table_cols(&def))?;
    Ok(scope)
}

fn table_cols(def: &rizzdb_core::TableDef) -> Vec<(String, DataType)> {
    def.live_columns()
        .map(|(_, col)| (col.name.clone(), col.data_type))
        .collect()
}

fn set_param(params: &mut [Option<DataType>], idx: usize, ty: DataType) {
    if idx > 0
        && let Some(slot) = params.get_mut(idx - 1)
        && slot.is_none()
    {
        *slot = Some(ty);
    }
}

fn infer_update_expr_params(
    expr: &SqlUpdateExpr,
    scope: &BindScope,
    expected: DataType,
    params: &mut [Option<DataType>],
) {
    match expr {
        SqlUpdateExpr::Default | SqlUpdateExpr::DecimalLiteral(_) => {}
        SqlUpdateExpr::Expr(e) => {
            if let SqlExpr::Param(idx) = e {
                set_param(params, *idx, expected);
            } else {
                infer_expr_params(e, scope, params);
            }
        }
    }
}

fn infer_expr_type(
    expr: &SqlExpr,
    scope: &BindScope,
    params: &[Option<DataType>],
) -> Option<DataType> {
    let mut param_copy = params.to_vec();
    let bound = crate::ir::bind_expr_in_scope_permissive(
        None::<&crate::ir::EmptyCatalog>,
        expr,
        scope,
        &mut param_copy,
    );
    let coerced = crate::coercion::TypeCoercer::coerce_expr(bound);
    coerced.describe_data_type()
}

/// [`infer_expr_type`] with `reader` for the tables of the expression's subqueries (a scalar
/// subquery types as its output column); falls back to the catalog-free inference when the
/// expression does not bind with the catalog (a subquery over a CTE).
fn infer_expr_type_in(
    reader: &impl CatalogLookup,
    expr: &SqlExpr,
    scope: &BindScope,
    params: &[Option<DataType>],
) -> Option<DataType> {
    let mut param_copy = params.to_vec();
    let bound =
        crate::ir::bind_expr_in_scope_permissive(Some(reader), expr, scope, &mut param_copy);
    crate::coercion::TypeCoercer::coerce_expr(bound)
        .describe_data_type()
        .or_else(|| infer_expr_type(expr, scope, params))
}

/// Infers the output [`DataType`] of `expr` against a column schema + qualifier list via the
/// unified SQL binder and `TypeCoercion` pass (`ADR-0062`).
pub fn infer_expr_type_in_meta(
    expr: &SqlExpr,
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Option<DataType> {
    let bound = crate::ir::bind_expr_in_meta_permissive(expr, base_cols, quals, &mut []);
    let coerced = crate::coercion::TypeCoercer::coerce_expr(bound);
    coerced.describe_data_type()
}

/// Output [`DataType`] of an aggregate function `func` over an optional input column type.
pub fn agg_output_type(func: AggFunc, input: Option<DataType>) -> DataType {
    crate::ir::agg_output_type(func, input)
}

fn infer_expr_params(expr: &SqlExpr, scope: &BindScope, params: &mut [Option<DataType>]) {
    match expr {
        SqlExpr::Cmp(_, a, b) | SqlExpr::BinOp(_, a, b) => {
            infer_expr_params(a, scope, params);
            infer_expr_params(b, scope, params);
            match (a.as_ref(), b.as_ref()) {
                (SqlExpr::Param(idx), other) | (other, SqlExpr::Param(idx)) => {
                    if let Some(ty) = infer_expr_type(other, scope, params) {
                        set_param(params, *idx, ty);
                    }
                }
                _ => {}
            }
        }
        SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            infer_expr_params(a, scope, params);
            infer_expr_params(b, scope, params);
            if let SqlExpr::Param(idx) = a.as_ref() {
                set_param(params, *idx, DataType::Bool);
            }
            if let SqlExpr::Param(idx) = b.as_ref() {
                set_param(params, *idx, DataType::Bool);
            }
        }
        SqlExpr::Not(a) => {
            infer_expr_params(a, scope, params);
            if let SqlExpr::Param(idx) = a.as_ref() {
                set_param(params, *idx, DataType::Bool);
            }
        }
        SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            infer_expr_params(a, scope, params);
        }
        SqlExpr::Like { expr, pattern, .. } => {
            infer_expr_params(expr, scope, params);
            infer_expr_params(pattern, scope, params);
            if let SqlExpr::Param(idx) = expr.as_ref() {
                set_param(params, *idx, DataType::Text);
            }
            if let SqlExpr::Param(idx) = pattern.as_ref() {
                set_param(params, *idx, DataType::Text);
            }
        }
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                infer_expr_params(a, scope, params);
            }
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                infer_expr_params(op, scope, params);
            }
            let op_ty = operand
                .as_deref()
                .and_then(|o| infer_expr_type(o, scope, params));
            for (w, t) in branches {
                infer_expr_params(w, scope, params);
                infer_expr_params(t, scope, params);
                if let SqlExpr::Param(idx) = w {
                    set_param(params, *idx, op_ty.unwrap_or(DataType::Bool));
                }
            }
            if let Some(el) = else_expr {
                infer_expr_params(el, scope, params);
            }
        }
        SqlExpr::Func { name, args } => {
            for a in args {
                infer_expr_params(a, scope, params);
            }
            if matches!(
                name.as_str(),
                "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" | "BTRIM" | "LENGTH" | "CHAR_LENGTH"
            ) {
                for a in args {
                    if let SqlExpr::Param(idx) = a {
                        set_param(params, *idx, DataType::Text);
                    }
                }
            }
            if name == "POSITION" {
                for a in args {
                    if let SqlExpr::Param(idx) = a {
                        set_param(params, *idx, DataType::Text);
                    }
                }
            }
            if matches!(name.as_str(), "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM")
                && args.len() == 2
            {
                let lt = infer_expr_type(&args[0], scope, params);
                let rt = infer_expr_type(&args[1], scope, params);
                if let (SqlExpr::Param(idx), Some(dt)) = (&args[0], rt) {
                    set_param(params, *idx, dt);
                }
                if let (SqlExpr::Param(idx), Some(dt)) = (&args[1], lt) {
                    set_param(params, *idx, dt);
                }
            }
            if matches!(
                name.as_str(),
                "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE"
            ) && let Some(SqlExpr::Param(idx)) = args.first()
            {
                set_param(params, *idx, DataType::Bool);
            }
            if matches!(name.as_str(), "PG_BETWEEN" | "PG_IN_LIST") && args.len() >= 2 {
                let target_dt = args.iter().find_map(|a| infer_expr_type(a, scope, params));
                if let Some(dt) = target_dt {
                    for a in args {
                        if let SqlExpr::Param(idx) = a {
                            set_param(params, *idx, dt);
                        }
                    }
                }
            }
            if matches!(name.as_str(), "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST") && args.len() >= 3 {
                let target_dt = args[1..]
                    .iter()
                    .find_map(|a| infer_expr_type(a, scope, params));
                if let Some(dt) = target_dt {
                    for a in &args[1..] {
                        if let SqlExpr::Param(idx) = a {
                            set_param(params, *idx, dt);
                        }
                    }
                }
            }
            if matches!(
                name.as_str(),
                "JSON_EXTRACT"
                    | "JSON_TEXT"
                    | "JSON_FIELD"
                    | "JSON_FIELD_TEXT"
                    | "JSON_INT"
                    | "JSON_FLOAT"
                    | "JSON_BOOL"
            ) {
                if let Some(SqlExpr::Param(idx)) = args.first() {
                    set_param(params, *idx, DataType::Json);
                }
                if let Some(SqlExpr::Param(idx)) = args.get(1) {
                    set_param(params, *idx, DataType::Text);
                }
            }
            if matches!(name.as_str(), "FTS_MATCH" | "BM25") {
                for a in args {
                    if let SqlExpr::Param(idx) = a {
                        set_param(params, *idx, DataType::Text);
                    }
                }
            }
            if name == "FTS_MATCH_COLS"
                && let Some(SqlExpr::Param(idx)) = args.last()
            {
                set_param(params, *idx, DataType::Text);
            }
        }
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
    }
}

type CteSchemaEntry = (String, std::sync::Arc<[(String, DataType)]>);

/// The columns of a `FROM` item (named as its column aliases say).
fn describe_table_ref(
    reader: &impl CatalogLookup,
    tref: &TableRef,
    ctes: &[CteSchemaEntry],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    let qual = tref.qualifier();
    let apply_aliases = |mut cols: Vec<(String, DataType)>| -> Result<Vec<(String, DataType)>> {
        if tref.column_aliases.len() > cols.len() {
            return Err(Error::InvalidQuery {
                message: format!(
                    "table {:?} has {} column(s) available but {} column alias(es) specified",
                    qual,
                    cols.len(),
                    tref.column_aliases.len()
                ),
            });
        }
        for (col, alias) in cols.iter_mut().zip(&tref.column_aliases) {
            col.0 = alias.clone();
        }
        Ok(cols)
    };
    if let Some((func_name, args)) = &tref.table_func {
        let empty = BindScope::new(crate::ScopeId(0));
        for a in args {
            infer_expr_params(a, &empty, params);
        }
        let col_ty = match func_name.as_str() {
            "GENERATE_SERIES" | "PG_PARTITION_ANCESTORS" => DataType::Int64,
            _ => {
                return Err(Error::InvalidQuery {
                    message: format!("unknown table function {func_name}"),
                });
            }
        };
        let mut cols = vec![(qual.clone(), col_ty)];
        if tref.with_ordinality {
            cols.push(("ordinality".to_owned(), DataType::Int64));
        }
        return apply_aliases(cols);
    }
    if let Some(sub) = &tref.subquery {
        return apply_aliases(describe_select(reader, sub, ctes, params)?);
    }
    if let Some((_, cte_cols)) = ctes.iter().rev().find(|(n, _)| *n == tref.name) {
        return Ok(cte_cols.to_vec());
    }
    let tid = reader.table_id(&tref.name)?;
    Ok(table_cols(&reader.table_def(tid)?))
}

fn describe_select(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
    outer_ctes: &[CteSchemaEntry],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    Ok(describe_select_opt(reader, select, outer_ctes, params)?
        .into_iter()
        .map(|(n, dt)| (n, dt.unwrap_or(DataType::Int64)))
        .collect())
}

fn describe_select_opt(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
    outer_ctes: &[CteSchemaEntry],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, Option<DataType>)>> {
    let rewritten = rewrite_json_dot_paths(reader, select);
    let select = rewritten.as_ref().unwrap_or(select);
    let mut ctes = outer_ctes.to_vec();
    for cte in &select.ctes {
        rizzdb_core::check_query_cancel()?;
        let mut cols = describe_select(reader, &cte.query, &ctes, params)?;
        if let Some(renames) = &cte.columns {
            for (c, new_name) in cols.iter_mut().zip(renames.iter()) {
                c.0 = new_name.clone();
            }
        }
        ctes.push((cte.name.clone(), std::sync::Arc::from(cols)));
    }

    let check_col_limit = |len: usize| -> Result<()> {
        crate::Limit::Columns.check(len, || "query".into())?;
        Ok(())
    };
    let mut scope = BindScope::new(crate::ScopeId(0));
    if let Some(from) = &select.from {
        let cols = describe_table_ref(reader, from, &ctes, params)?;
        scope.push_item(Some(from.qualifier()), &cols)?;
    }
    for j in &select.joins {
        let right = describe_table_ref(reader, &j.table, &ctes, params)?;
        let joined = scope.push_join(Some(j.table.qualifier()), &right, j.natural)?;
        if let Some(on) = &j.on {
            infer_expr_params(on, &scope, params);
        }
        scope.close_join(j.kind, &joined);
    }
    if let Some(f) = &select.filter {
        infer_expr_params(f, &scope, params);
    }
    for g in &select.group_by {
        infer_expr_params(g, &scope, params);
    }
    if let Some(h) = &select.having {
        infer_expr_params(h, &scope, params);
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            infer_expr_params(expr, &scope, params);
        }
    }
    if let Some(le) = &select.limit_expr {
        if let SqlExpr::Param(idx) = le.as_ref() {
            set_param(params, *idx, DataType::Int64);
        } else {
            infer_expr_params(le, &scope, params);
        }
    }
    if let Some(oe) = &select.offset_expr {
        if let SqlExpr::Param(idx) = oe.as_ref() {
            set_param(params, *idx, DataType::Int64);
        } else {
            infer_expr_params(oe, &scope, params);
        }
    }

    let mut out: Vec<(String, Option<DataType>)> = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        check_col_limit(out.len().saturating_add(1))?;
        match item {
            SelectItem::Wildcard => {
                check_col_limit(out.len().saturating_add(scope.entries.len()))?;
                for e in scope.star() {
                    out.push((e.name.clone(), Some(e.binding.data_type)));
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for e in scope.qualified_star(qual) {
                    found = true;
                    check_col_limit(out.len().saturating_add(1))?;
                    out.push((e.name.clone(), Some(e.binding.data_type)));
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
            }
            SelectItem::Column { col, alias } => {
                let dt = resolve_type(&scope, col).ok_or_else(|| Error::UnknownColumnName {
                    name: col.column.clone(),
                })?;
                let name = alias.clone().unwrap_or_else(|| col.column.clone());
                out.push((name, Some(dt)));
            }
            SelectItem::Agg { func, col, alias } => {
                let input_ty =
                    match col {
                        None => None,
                        Some(c) => Some(resolve_type(&scope, c).ok_or_else(|| {
                            Error::UnknownColumnName {
                                name: c.column.clone(),
                            }
                        })?),
                    };
                let name = alias.clone().unwrap_or_else(|| match (func, col) {
                    (AggFunc::Count, None) => "count".to_owned(),
                    (_, Some(c)) => format!("{}_{}", agg_fn_name(*func), c.column),
                    (_, None) => agg_fn_name(*func).to_owned(),
                });
                out.push((name, Some(agg_output_type(*func, input_ty))));
            }
            SelectItem::Expr { expr, alias } => {
                let dt = infer_expr_type_in(reader, expr, &scope, params);
                let name = alias.clone().unwrap_or_else(|| format!("expr_{i}"));
                out.push((name, dt));
            }
        }
    }
    for (_, branch) in &select.unions {
        let branch_cols = describe_select_opt(reader, branch, &ctes, params)?;
        if branch_cols.len() != out.len() {
            return Err(Error::InvalidQuery {
                message: format!(
                    "each UNION query must have the same number of columns ({} vs {})",
                    out.len(),
                    branch_cols.len()
                ),
            });
        }
        for (dst, (_, src_ty)) in out.iter_mut().zip(branch_cols) {
            if let Some(common) = rizzdb_core::select_common_type_opt([dst.1, src_ty]) {
                dst.1 = Some(common);
            }
        }
    }
    Ok(out)
}

/// Returns a per-output-column boolean mask identifying expanded output positions of `select`
/// whose inferred type is untyped `NULL` (so `UNION` can adopt a peer branch's concrete type
/// even when earlier items are wildcards `*` / `t.*`).
pub fn describe_select_untyped_nulls(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
) -> Vec<bool> {
    let mut params = Vec::new();
    match describe_select_opt(reader, select, &[], &mut params) {
        Ok(cols) => cols.into_iter().map(|(_, ty)| ty.is_none()).collect(),
        Err(_) => Vec::new(),
    }
}

fn agg_fn_name(func: AggFunc) -> &'static str {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => "count",
        AggFunc::Sum | AggFunc::SumDistinct => "sum",
        AggFunc::Avg | AggFunc::AvgDistinct => "avg",
        AggFunc::Min => "min",
        AggFunc::Max => "max",
    }
}

/// Resolves a live column name on `def` using exact post-folding PostgreSQL identity.
fn live_col_ci(def: &rizzdb_core::TableDef, name: &str) -> Option<rizzdb_core::ColumnId> {
    def.live_column_named(name)
}

/// Describes the output column names and types for a DML `RETURNING <items>` clause against `def`,
/// also inferring any positional parameter types referenced in `RETURNING` expressions.
pub fn describe_returning_items(
    def: &rizzdb_core::TableDef,
    items: &[SelectItem],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    let mut scope = BindScope::new(crate::ScopeId(0));
    scope.push_item(Some(def.name.clone()), &table_cols(def))?;
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            infer_expr_params(expr, &scope, params);
        }
    }
    let mut out = Vec::new();
    // Each wildcard adds the whole table: check the width before expanding it.
    let check_width = |len: usize, add: usize| -> Result<()> {
        crate::Limit::Columns.check(len.saturating_add(add), || "RETURNING projection".into())?;
        Ok(())
    };
    for (i, item) in items.iter().enumerate() {
        let add = match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => scope.entries.len(),
            _ => 1,
        };
        check_width(out.len(), add)?;
        match item {
            SelectItem::Wildcard => {
                for e in &scope.entries {
                    out.push((e.name.clone(), e.binding.data_type));
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                if qual != &def.name {
                    return Err(Error::InvalidQuery {
                        message: format!(
                            "table qualifier {qual:?} does not match target table {:?} in RETURNING",
                            def.name
                        ),
                    });
                }
                for e in &scope.entries {
                    out.push((e.name.clone(), e.binding.data_type));
                }
            }
            SelectItem::Column { col, alias } => {
                let dt = resolve_type(&scope, col).ok_or_else(|| Error::UnknownColumnName {
                    name: col.column.clone(),
                })?;
                let name = alias.clone().unwrap_or_else(|| col.column.clone());
                out.push((name, dt));
            }
            SelectItem::Agg { .. } => {
                return Err(Error::InvalidQuery {
                    message: "aggregate functions are not allowed in RETURNING".to_owned(),
                });
            }
            SelectItem::Expr { expr, alias } => {
                let dt = infer_expr_type(expr, &scope, params).unwrap_or(DataType::Int64);
                let name = alias.clone().unwrap_or_else(|| format!("expr_{i}"));
                out.push((name, dt));
            }
        }
    }
    Ok(out)
}

/// Describes parameter types and output column metadata for a parsed SQL [`Statement`].
pub fn describe_stmt(
    reader: &impl CatalogLookup,
    stmt: &Statement,
    param_count: usize,
) -> Result<PreparedDescription> {
    describe_stmt_with_hints(reader, stmt, param_count, &[])
}

/// Like [`describe_stmt`], but seeds unknown parameter slots with caller-supplied type hints
/// (e.g. client-declared OIDs from a PostgreSQL Extended Query `Parse` message).
pub fn describe_stmt_with_hints(
    reader: &impl CatalogLookup,
    stmt: &Statement,
    param_count: usize,
    param_hints: &[Option<DataType>],
) -> Result<PreparedDescription> {
    let mut param_types = vec![None; param_count];
    for (dst, &hint) in param_types.iter_mut().zip(param_hints) {
        if hint.is_some() {
            *dst = hint;
        }
    }
    match stmt {
        Statement::Select(select) => {
            let cols = describe_select(reader, select, &[], &mut param_types)?;
            Ok(PreparedDescription {
                param_types,
                columns: Some(cols),
            })
        }
        Statement::Explain { query, .. } => {
            let _ = describe_select(reader, query, &[], &mut param_types)?;
            Ok(PreparedDescription {
                param_types,
                columns: Some(vec![("QUERY PLAN".to_owned(), DataType::Text)]),
            })
        }
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let target_types: Vec<DataType> = match columns {
                Some(names) => names
                    .iter()
                    .map(|n| {
                        let cid = live_col_ci(&def, n)
                            .ok_or_else(|| Error::UnknownColumnName { name: n.clone() })?;
                        Ok(def.columns[cid.index()].data_type)
                    })
                    .collect::<Result<_>>()?,
                None => def.live_columns().map(|(_, c)| c.data_type).collect(),
            };
            match source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for (val, &ty) in row.iter().zip(target_types.iter()) {
                            if let InsertValue::Expr(e) = val {
                                if let SqlExpr::Param(idx) = e {
                                    set_param(&mut param_types, *idx, ty);
                                } else {
                                    infer_expr_params(
                                        e,
                                        &BindScope::new(crate::ScopeId(0)),
                                        &mut param_types,
                                    );
                                }
                            }
                        }
                    }
                }
                InsertSource::Select(sel) => {
                    let _ = describe_select(reader, sel, &[], &mut param_types)?;
                }
            }
            if let Some(OnConflictClause {
                action:
                    ConflictAction::DoUpdate {
                        assignments,
                        filter,
                    },
                ..
            }) = on_conflict
            {
                let mut scope = table_scope(reader, table, table.clone())?;
                scope.push_item(Some("excluded".to_owned()), &table_cols(&def))?;
                for (col_name, expr) in assignments {
                    let cid =
                        live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                            name: col_name.clone(),
                        })?;
                    let ty = def.columns[cid.index()].data_type;
                    infer_update_expr_params(expr, &scope, ty, &mut param_types);
                }
                if let Some(f) = filter {
                    infer_expr_params(f, &scope, &mut param_types);
                }
            }
            let out_cols = returning
                .as_deref()
                .map(|items| describe_returning_items(&def, items, &mut param_types))
                .transpose()?;
            Ok(PreparedDescription {
                param_types,
                columns: out_cols,
            })
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let scope = table_scope(reader, table, table.clone())?;
            for (col_name, expr) in assignments {
                let cid = live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                let ty = def.columns[cid.index()].data_type;
                infer_update_expr_params(expr, &scope, ty, &mut param_types);
            }
            if let Some(f) = filter {
                infer_expr_params(f, &scope, &mut param_types);
            }
            let out_cols = returning
                .as_deref()
                .map(|items| describe_returning_items(&def, items, &mut param_types))
                .transpose()?;
            Ok(PreparedDescription {
                param_types,
                columns: out_cols,
            })
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let scope = table_scope(reader, table, table.clone())?;
            if let Some(f) = filter {
                infer_expr_params(f, &scope, &mut param_types);
            }
            let out_cols = returning
                .as_deref()
                .map(|items| describe_returning_items(&def, items, &mut param_types))
                .transpose()?;
            Ok(PreparedDescription {
                param_types,
                columns: out_cols,
            })
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropIndex { .. }
        | Statement::DropTable { .. }
        | Statement::AlterTable { .. }
        | Statement::Truncate { .. }
        | Statement::Checkpoint
        | Statement::CompactTable { .. }
        | Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::RollbackToSavepoint { .. } => Ok(PreparedDescription {
            param_types,
            columns: None,
        }),
    }
}

fn expr_has_matching_col(expr: &SqlExpr, pred: &dyn Fn(&ColRef) -> bool) -> bool {
    match expr {
        SqlExpr::Column(c) => pred(c),
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| expr_has_matching_col(a, pred)),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_has_matching_col(a, pred) || expr_has_matching_col(b, pred)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_matching_col(a, pred),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_matching_col(expr, pred) || expr_has_matching_col(pattern, pred)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_has_matching_col(e, pred))
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_matching_col(w, pred) || expr_has_matching_col(t, pred))
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_has_matching_col(e, pred))
        }
        SqlExpr::Func { args, .. } => args.iter().any(|a| expr_has_matching_col(a, pred)),
    }
}

fn select_has_matching_col(select: &SelectStmt, pred: &dyn Fn(&ColRef) -> bool) -> bool {
    select.items.iter().any(|it| match it {
        SelectItem::Column { col, .. } => pred(col),
        SelectItem::Agg { col: Some(c), .. } => pred(c),
        SelectItem::Expr { expr, .. } => expr_has_matching_col(expr, pred),
        SelectItem::Wildcard
        | SelectItem::QualifiedWildcard(_)
        | SelectItem::Agg { col: None, .. } => false,
    }) || select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_matching_col(f, pred))
        || select
            .group_by
            .iter()
            .any(|g| expr_has_matching_col(g, pred))
        || select
            .having
            .as_ref()
            .is_some_and(|h| expr_has_matching_col(h, pred))
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Col(c) => pred(c),
            OrderTarget::Expr(e) => expr_has_matching_col(e, pred),
            OrderTarget::Agg { .. } | OrderTarget::Ordinal(_) => false,
        })
        || select.joins.iter().any(|j| {
            j.on.as_ref()
                .is_some_and(|e| expr_has_matching_col(e, pred))
        })
}

/// Rewrites 2-part JSON dot-path references `json_col.key` to `JSON_TEXT(json_col, 'key')` when
/// `json_col` does not match any table or alias in scope and uniquely names a live `DataType::Json`
/// column (ADR-0049). Returns `None` if no rewrite is needed.
pub fn rewrite_json_dot_paths(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
) -> Option<SelectStmt> {
    let from = select.from.as_ref()?;
    if !select_has_matching_col(select, &|c| c.table.is_some()) {
        return None;
    }
    let mut qualifiers: Vec<String> = Vec::new();
    let mut json_cols: Vec<String> = Vec::new();
    let mut inspect_tref = |tr: &TableRef| {
        qualifiers.push(tr.qualifier());
        if tr.subquery.is_none()
            && let Ok(tid) = reader.table_id(&tr.name)
            && let Ok(def) = reader.table_def(tid)
        {
            for (_, col) in def.live_columns() {
                if col.data_type == DataType::Json {
                    json_cols.push(col.name.clone());
                }
            }
        }
    };
    inspect_tref(from);
    for j in &select.joins {
        inspect_tref(&j.table);
    }
    if json_cols.is_empty() {
        return None;
    }

    let is_json_dot = |c: &ColRef| -> bool {
        let Some(prefix) = &c.table else {
            return false;
        };
        if qualifiers.iter().any(|q| q == prefix) {
            return false;
        }
        json_cols.iter().filter(|jc| *jc == prefix).count() == 1
    };

    if !select_has_matching_col(select, &is_json_dot) {
        return None;
    }

    let mut changed = false;
    let rewrite_col = |c: &ColRef, changed: &mut bool| -> SqlExpr {
        if is_json_dot(c) {
            *changed = true;
            SqlExpr::Func {
                name: "JSON_TEXT".to_owned(),
                args: vec![
                    SqlExpr::Column(ColRef {
                        table: None,
                        column: c.table.clone().expect("checked"),
                    }),
                    SqlExpr::Literal(Value::text(&c.column)),
                ],
            }
        } else {
            SqlExpr::Column(c.clone())
        }
    };

    fn rewrite_expr(
        expr: &SqlExpr,
        is_json_dot: &dyn Fn(&ColRef) -> bool,
        rc: &dyn Fn(&ColRef, &mut bool) -> SqlExpr,
        changed: &mut bool,
    ) -> SqlExpr {
        match expr {
            SqlExpr::Column(c) => rc(c, changed),
            SqlExpr::Agg { func, arg } => SqlExpr::Agg {
                func: *func,
                arg: arg
                    .as_deref()
                    .map(|a| Box::new(rewrite_expr(a, is_json_dot, rc, changed))),
            },
            SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
            SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
                *op,
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::And(a, b) => SqlExpr::And(
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::Or(a, b) => SqlExpr::Or(
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::Not(a) => SqlExpr::Not(Box::new(rewrite_expr(a, is_json_dot, rc, changed))),
            SqlExpr::IsNull(a) => {
                SqlExpr::IsNull(Box::new(rewrite_expr(a, is_json_dot, rc, changed)))
            }
            SqlExpr::Like {
                expr,
                pattern,
                negated,
            } => SqlExpr::Like {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                pattern: Box::new(rewrite_expr(pattern, is_json_dot, rc, changed)),
                negated: *negated,
            },
            SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
                *op,
                Box::new(rewrite_expr(a, is_json_dot, rc, changed)),
                Box::new(rewrite_expr(b, is_json_dot, rc, changed)),
            ),
            SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(rewrite_expr(a, is_json_dot, rc, changed))),
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => SqlExpr::Case {
                operand: operand
                    .as_deref()
                    .map(|e| Box::new(rewrite_expr(e, is_json_dot, rc, changed))),
                branches: branches
                    .iter()
                    .map(|(w, t)| {
                        (
                            rewrite_expr(w, is_json_dot, rc, changed),
                            rewrite_expr(t, is_json_dot, rc, changed),
                        )
                    })
                    .collect(),
                else_expr: else_expr
                    .as_deref()
                    .map(|e| Box::new(rewrite_expr(e, is_json_dot, rc, changed))),
            },
            SqlExpr::Func { name, args } => {
                if name == "JSON_TEXT"
                    && args.len() == 2
                    && let SqlExpr::Column(c) = &args[0]
                    && let SqlExpr::Literal(Value::Text(rest)) = &args[1]
                    && is_json_dot(c)
                {
                    *changed = true;
                    return SqlExpr::Func {
                        name: name.clone(),
                        args: vec![
                            SqlExpr::Column(ColRef {
                                table: None,
                                column: c.table.clone().expect("checked"),
                            }),
                            SqlExpr::Literal(Value::text(&format!("{}.{}", c.column, rest))),
                        ],
                    };
                }
                SqlExpr::Func {
                    name: name.clone(),
                    args: args
                        .iter()
                        .map(|a| rewrite_expr(a, is_json_dot, rc, changed))
                        .collect(),
                }
            }
            SqlExpr::Cast { expr, target } => SqlExpr::Cast {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                target: target.clone(),
            },
            SqlExpr::InSet {
                expr,
                values,
                negated,
            } => SqlExpr::InSet {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                values: std::sync::Arc::clone(values),
                negated: *negated,
            },
            SqlExpr::InSubquery { .. }
            | SqlExpr::Exists { .. }
            | SqlExpr::ScalarSubquery(_)
            | SqlExpr::ArraySubquery(_) => expr.clone(),
        }
    }

    let items: Vec<SelectItem> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Column { col, alias } if is_json_dot(col) => {
                let expr = rewrite_col(col, &mut changed);
                SelectItem::Expr {
                    expr,
                    alias: alias.clone().or_else(|| Some(col.column.clone())),
                }
            }
            SelectItem::Agg {
                func,
                col: Some(c),
                alias,
            } if is_json_dot(c) => {
                let inner = rewrite_col(c, &mut changed);
                SelectItem::Expr {
                    expr: SqlExpr::Agg {
                        func: *func,
                        arg: Some(Box::new(inner)),
                    },
                    alias: alias.clone(),
                }
            }
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: rewrite_expr(expr, &is_json_dot, &rewrite_col, &mut changed),
                alias: alias.clone(),
            },
            other => other.clone(),
        })
        .collect();
    let filter = select
        .filter
        .as_ref()
        .map(|f| rewrite_expr(f, &is_json_dot, &rewrite_col, &mut changed));
    let group_by: Vec<SqlExpr> = select
        .group_by
        .iter()
        .map(|g| rewrite_expr(g, &is_json_dot, &rewrite_col, &mut changed))
        .collect();
    let having = select
        .having
        .as_ref()
        .map(|h| rewrite_expr(h, &is_json_dot, &rewrite_col, &mut changed));
    let order_by: Vec<OrderItem> = select
        .order_by
        .iter()
        .map(|o| {
            let target = match &o.target {
                OrderTarget::Col(c) if is_json_dot(c) => {
                    OrderTarget::Expr(rewrite_col(c, &mut changed))
                }
                OrderTarget::Expr(e) => {
                    OrderTarget::Expr(rewrite_expr(e, &is_json_dot, &rewrite_col, &mut changed))
                }
                other => other.clone(),
            };
            OrderItem {
                target,
                order: o.order,
            }
        })
        .collect();
    let joins: Vec<JoinClause> = select
        .joins
        .iter()
        .map(|j| JoinClause {
            kind: j.kind,
            natural: j.natural,
            table: j.table.clone(),
            on: j
                .on
                .as_ref()
                .map(|e| rewrite_expr(e, &is_json_dot, &rewrite_col, &mut changed)),
        })
        .collect();

    if !changed {
        return None;
    }
    Some(SelectStmt {
        ctes: select.ctes.clone(),
        distinct: select.distinct,
        items,
        from: select.from.clone(),
        joins,
        filter,
        group_by,
        having,
        order_by,
        limit: select.limit,
        offset: select.offset,
        limit_expr: select.limit_expr.clone(),
        offset_expr: select.offset_expr.clone(),
        unions: select.unions.clone(),
    })
}
