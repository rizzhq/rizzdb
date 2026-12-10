//! Statement metadata description (`PreparedSql::describe`) for PostgreSQL Extended Query
//! (`Describe`) and client drivers (`tokio-postgres`, `sqlx`, `psycopg`).

use rizzdb_core::{DataType, Error, Result, Value};

use crate::AggFunc;
use crate::reader::Reader;

use super::parser::{
    ColRef, SelectItem, SelectStmt, SqlArg, SqlExpr, SqlUpdateExpr, Statement, TableRef,
};

/// Result of describing a [`super::PreparedSql`] statement against the current catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedDescription {
    /// Inferred data type for each positional parameter (`$1..=$N`; `None` if unconstrained).
    pub param_types: Vec<Option<DataType>>,
    /// Output column names and types (`None` for statements that return no rows, e.g. DML/DDL).
    pub columns: Option<Vec<(String, DataType)>>,
}

struct ScopeCol {
    qualifier: Option<String>,
    name: String,
    data_type: DataType,
}

fn value_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

fn resolve_scope_col<'a>(scope: &'a [ScopeCol], r: &ColRef) -> Option<&'a ScopeCol> {
    if let Some(q) = &r.table {
        return scope.iter().find(|c| {
            c.qualifier
                .as_deref()
                .is_some_and(|cq| cq.eq_ignore_ascii_case(q))
                && c.name.eq_ignore_ascii_case(&r.column)
        });
    }
    scope
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(&r.column))
}

fn table_scope_cols(
    reader: &impl Reader,
    name: &str,
    qualifier: Option<String>,
) -> Result<Vec<ScopeCol>> {
    let tid = reader.table_id(name)?;
    let def = reader.table_def(tid)?;
    Ok(def
        .live_columns()
        .map(|(_, col)| ScopeCol {
            qualifier: qualifier.clone(),
            name: col.name.clone(),
            data_type: col.data_type,
        })
        .collect())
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
    expected: DataType,
    params: &mut [Option<DataType>],
) {
    match expr {
        SqlUpdateExpr::Param(idx) => set_param(params, *idx, expected),
        SqlUpdateExpr::BinOp(_, a, b) => {
            infer_update_expr_params(a, expected, params);
            infer_update_expr_params(b, expected, params);
        }
        SqlUpdateExpr::Literal(_) | SqlUpdateExpr::Column(_) => {}
    }
}

fn infer_expr_type(
    expr: &SqlExpr,
    scope: &[ScopeCol],
    params: &[Option<DataType>],
) -> Option<DataType> {
    match expr {
        SqlExpr::Column(c) => resolve_scope_col(scope, c).map(|sc| sc.data_type),
        SqlExpr::Literal(v) => value_type(v),
        SqlExpr::Param(idx) => idx
            .checked_sub(1)
            .and_then(|i| params.get(i).copied().flatten()),
        SqlExpr::Agg { func, arg } => {
            let inner_ty = arg
                .as_deref()
                .and_then(|a| infer_expr_type(a, scope, params));
            Some(agg_output_type(*func, inner_ty))
        }
        SqlExpr::Cmp(..)
        | SqlExpr::And(..)
        | SqlExpr::Or(..)
        | SqlExpr::Not(_)
        | SqlExpr::IsNull(_)
        | SqlExpr::Like { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::InSet { .. }
        | SqlExpr::Exists { .. } => Some(DataType::Bool),
        SqlExpr::Neg(a) => infer_expr_type(a, scope, params),
        SqlExpr::BinOp(_, a, b) => {
            infer_expr_type(a, scope, params).or_else(|| infer_expr_type(b, scope, params))
        }
        SqlExpr::Case {
            branches,
            else_expr,
            ..
        } => branches
            .iter()
            .find_map(|(_, t)| infer_expr_type(t, scope, params))
            .or_else(|| {
                else_expr
                    .as_deref()
                    .and_then(|e| infer_expr_type(e, scope, params))
            }),
        SqlExpr::Func { name, args } => match name.as_str() {
            "LENGTH" | "CHAR_LENGTH" | "JSON_INT" => Some(DataType::Int64),
            "JSON_FLOAT" | "BM25" => Some(DataType::Float64),
            "JSON_BOOL" | "FTS_MATCH" | "FTS_MATCH_COLS" => Some(DataType::Bool),
            "JSON_EXTRACT" => Some(DataType::Json),
            "LOWER" | "UPPER" | "TRIM" | "SUBSTR" | "SUBSTRING" | "JSON_TEXT" => {
                Some(DataType::Text)
            }
            "ABS" | "COALESCE" | "NULLIF" => {
                args.iter().find_map(|a| infer_expr_type(a, scope, params))
            }
            _ => None,
        },
        SqlExpr::Cast { data_type, .. } => Some(*data_type),
        SqlExpr::ScalarSubquery(_) => None,
    }
}

pub(super) fn infer_expr_type_in_meta(
    expr: &SqlExpr,
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Option<DataType> {
    let scope: Vec<ScopeCol> = base_cols
        .iter()
        .enumerate()
        .map(|(idx, (name, dt))| ScopeCol {
            qualifier: quals.get(idx).filter(|q| !q.is_empty()).cloned(),
            name: name.clone(),
            data_type: *dt,
        })
        .collect();
    infer_expr_type(expr, &scope, &[])
}

pub(super) fn agg_output_type(func: AggFunc, input: Option<DataType>) -> DataType {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => DataType::Int64,
        AggFunc::Avg | AggFunc::AvgDistinct => DataType::Float64,
        AggFunc::Sum | AggFunc::SumDistinct => input
            .and_then(DataType::sum_type)
            .unwrap_or(DataType::Int64),
        AggFunc::Min | AggFunc::Max => input.unwrap_or(DataType::Int64),
    }
}

fn infer_expr_params(expr: &SqlExpr, scope: &[ScopeCol], params: &mut [Option<DataType>]) {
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
                "LOWER" | "UPPER" | "TRIM" | "LENGTH" | "CHAR_LENGTH"
            ) && let Some(SqlExpr::Param(idx)) = args.first()
            {
                set_param(params, *idx, DataType::Text);
            }
            if matches!(
                name.as_str(),
                "JSON_EXTRACT" | "JSON_TEXT" | "JSON_INT" | "JSON_FLOAT" | "JSON_BOOL"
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
        | SqlExpr::ScalarSubquery(_) => {}
    }
}

fn describe_table_ref(
    reader: &impl Reader,
    tref: &TableRef,
    ctes: &[(String, Vec<(String, DataType)>)],
    params: &mut [Option<DataType>],
) -> Result<Vec<ScopeCol>> {
    let qual = tref.alias.clone().unwrap_or_else(|| tref.name.clone());
    if let Some(sub) = &tref.subquery {
        let sub_cols = describe_select(reader, sub, ctes, params)?;
        return Ok(sub_cols
            .into_iter()
            .map(|(name, data_type)| ScopeCol {
                qualifier: Some(qual.clone()),
                name,
                data_type,
            })
            .collect());
    }
    if let Some((_, cte_cols)) = ctes
        .iter()
        .rev()
        .find(|(n, _)| n.eq_ignore_ascii_case(&tref.name))
    {
        return Ok(cte_cols
            .iter()
            .map(|(name, data_type)| ScopeCol {
                qualifier: Some(qual.clone()),
                name: name.clone(),
                data_type: *data_type,
            })
            .collect());
    }
    table_scope_cols(reader, &tref.name, Some(qual))
}

fn describe_select(
    reader: &impl Reader,
    select: &SelectStmt,
    outer_ctes: &[(String, Vec<(String, DataType)>)],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    let rewritten = super::rewrite_json_dot_paths(reader, select);
    let select = rewritten.as_ref().unwrap_or(select);
    let mut ctes = outer_ctes.to_vec();
    for cte in &select.ctes {
        let mut cols = describe_select(reader, &cte.query, &ctes, params)?;
        if let Some(renames) = &cte.columns {
            for (c, new_name) in cols.iter_mut().zip(renames.iter()) {
                c.0 = new_name.clone();
            }
        }
        ctes.push((cte.name.clone(), cols));
    }

    let mut scope: Vec<ScopeCol> = Vec::new();
    if let Some(from) = &select.from {
        scope.extend(describe_table_ref(reader, from, &ctes, params)?);
    }
    for j in &select.joins {
        scope.extend(describe_table_ref(reader, &j.table, &ctes, params)?);
        if let Some(on) = &j.on {
            infer_expr_params(on, &scope, params);
        }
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

    let mut out = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                for sc in &scope {
                    out.push((sc.name.clone(), sc.data_type));
                }
            }
            SelectItem::Column { col, alias } => {
                let sc =
                    resolve_scope_col(&scope, col).ok_or_else(|| Error::UnknownColumnName {
                        name: col.column.clone(),
                    })?;
                let name = alias.clone().unwrap_or_else(|| sc.name.clone());
                out.push((name, sc.data_type));
            }
            SelectItem::Agg { func, col, alias } => {
                let input_ty = match col {
                    None => None,
                    Some(c) => Some(
                        resolve_scope_col(&scope, c)
                            .ok_or_else(|| Error::UnknownColumnName {
                                name: c.column.clone(),
                            })?
                            .data_type,
                    ),
                };
                let name = alias.clone().unwrap_or_else(|| match (func, col) {
                    (AggFunc::Count, None) => "count".to_owned(),
                    (_, Some(c)) => format!("{}_{}", agg_fn_name(*func), c.column),
                    (_, None) => agg_fn_name(*func).to_owned(),
                });
                out.push((name, agg_output_type(*func, input_ty)));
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

fn agg_fn_name(func: AggFunc) -> &'static str {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => "count",
        AggFunc::Sum | AggFunc::SumDistinct => "sum",
        AggFunc::Avg | AggFunc::AvgDistinct => "avg",
        AggFunc::Min => "min",
        AggFunc::Max => "max",
    }
}

pub(super) fn describe_stmt(
    reader: &impl Reader,
    stmt: &Statement,
    param_count: usize,
) -> Result<PreparedDescription> {
    let mut param_types = vec![None; param_count];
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
            rows,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let target_types: Vec<DataType> = match columns {
                Some(names) => names
                    .iter()
                    .map(|n| {
                        let cid = def
                            .live_column_named(n)
                            .ok_or_else(|| Error::UnknownColumnName { name: n.clone() })?;
                        Ok(def.columns[cid.index()].data_type)
                    })
                    .collect::<Result<_>>()?,
                None => def.live_columns().map(|(_, c)| c.data_type).collect(),
            };
            for row in rows {
                for (arg, &ty) in row.iter().zip(target_types.iter()) {
                    if let SqlArg::Param(idx) = arg {
                        set_param(&mut param_types, *idx, ty);
                    }
                }
            }
            Ok(PreparedDescription {
                param_types,
                columns: None,
            })
        }
        Statement::Update {
            table,
            assignments,
            filter,
        } => {
            let tid = reader.table_id(table)?;
            let def = reader.table_def(tid)?;
            let scope = table_scope_cols(reader, table, Some(table.clone()))?;
            for (col_name, expr) in assignments {
                let cid =
                    def.live_column_named(col_name)
                        .ok_or_else(|| Error::UnknownColumnName {
                            name: col_name.clone(),
                        })?;
                let ty = def.columns[cid.index()].data_type;
                infer_update_expr_params(expr, ty, &mut param_types);
            }
            if let Some(f) = filter {
                infer_expr_params(f, &scope, &mut param_types);
            }
            Ok(PreparedDescription {
                param_types,
                columns: None,
            })
        }
        Statement::Delete { table, filter } => {
            let scope = table_scope_cols(reader, table, Some(table.clone()))?;
            if let Some(f) = filter {
                infer_expr_params(f, &scope, &mut param_types);
            }
            Ok(PreparedDescription {
                param_types,
                columns: None,
            })
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropIndex { .. }
        | Statement::DropTable { .. }
        | Statement::AlterTable { .. }
        | Statement::Truncate { .. } => Ok(PreparedDescription {
            param_types,
            columns: None,
        }),
    }
}
