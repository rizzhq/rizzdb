//! Statement metadata description (`PreparedSql::describe`) for PostgreSQL Extended Query
//! (`Describe`) and client drivers (`tokio-postgres`, `sqlx`, `psycopg`).

use rizzdb_core::ast::{AggFunc, BoundExpr};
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

struct ScopeCol {
    qualifier: Option<String>,
    name: String,
    data_type: DataType,
}

fn value_type(v: &Value) -> Option<DataType> {
    BoundExpr::Literal(v.clone()).data_type()
}

fn resolve_scope_col<'a>(scope: &'a [ScopeCol], r: &ColRef) -> Option<&'a ScopeCol> {
    if let Some(q) = &r.table {
        return scope
            .iter()
            .find(|c| c.qualifier.as_deref() == Some(q.as_str()) && c.name == r.column);
    }
    scope.iter().find(|c| c.name == r.column)
}

fn table_scope_cols(
    reader: &impl CatalogLookup,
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
    scope: &[ScopeCol],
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

fn fold_common_types(iter: impl IntoIterator<Item = Option<DataType>>) -> Option<DataType> {
    let mut acc: Option<DataType> = None;
    for dt in iter.into_iter().flatten() {
        acc = Some(match acc {
            None => dt,
            Some(prev) => prev.common_type(dt)?,
        });
    }
    acc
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
        SqlExpr::BinOp(op, a, b) => {
            let la = infer_expr_type(a, scope, params);
            let rb = infer_expr_type(b, scope, params);
            match (la, rb) {
                (Some(x), Some(y)) => {
                    x.arith_result(y, matches!(op, crate::parser::SqlArithOp::Div))
                }
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            }
        }
        SqlExpr::Case {
            branches,
            else_expr,
            ..
        } => fold_common_types(
            branches
                .iter()
                .map(|(_, t)| infer_expr_type(t, scope, params))
                .chain(
                    else_expr
                        .as_deref()
                        .map(|e| infer_expr_type(e, scope, params)),
                ),
        ),
        SqlExpr::Func { name, args } => match name.as_str() {
            "LENGTH"
            | "CHAR_LENGTH"
            | "CHARACTER_LENGTH"
            | "OCTET_LENGTH"
            | "POSITION"
            | "STRPOS"
            | "JSON_INT"
            | "PG_BACKEND_PID"
            | "ARRAY_UPPER"
            | "PG_PARTITION_ANCESTORS"
            | "TO_REGTYPE"
            | "TO_REGCLASS"
            | "TO_REGNAMESPACE" => Some(DataType::Int64),
            "JSON_FLOAT" | "BM25" | "EXTRACT" | "DATE_PART" | "SQRT" | "POWER" | "POW" | "EXP"
            | "LN" => Some(DataType::Float64),
            "JSON_BOOL"
            | "IS_DISTINCT_FROM"
            | "IS_NOT_DISTINCT_FROM"
            | "PG_IS_TRUE"
            | "PG_IS_NOT_TRUE"
            | "PG_IS_FALSE"
            | "PG_IS_NOT_FALSE"
            | "PG_BETWEEN"
            | "PG_IN_LIST"
            | "PG_CMP_ANY_LIST"
            | "PG_CMP_ALL_LIST"
            | "PG_CMP_ANY_ARRAY"
            | "PG_CMP_ALL_ARRAY"
            | "FTS_MATCH"
            | "FTS_MATCH_COLS"
            | "PG_TABLE_IS_VISIBLE"
            | "PG_TYPE_IS_VISIBLE"
            | "PG_REGEX_MATCH"
            | "PG_REGEX_IMATCH"
            | "PG_ANY_EQ"
            | "PG_RELATION_IS_PUBLISHABLE"
            | "PG_LIKE_ESCAPE"
            | "PG_ILIKE_ESCAPE"
            | "PG_COLLATION_IS_VISIBLE" => Some(DataType::Bool),
            "JSON_EXTRACT" | "JSON_FIELD" | "JSON_BUILD_OBJECT" | "JSONB_BUILD_OBJECT" => {
                Some(DataType::Json)
            }
            "PG_REGCLASS" => {
                if args.first().and_then(|a| infer_expr_type(a, scope, params))
                    == Some(DataType::Text)
                {
                    Some(DataType::Int64)
                } else {
                    Some(DataType::Text)
                }
            }
            "LOWER"
            | "UPPER"
            | "TRIM"
            | "LTRIM"
            | "RTRIM"
            | "BTRIM"
            | "SUBSTR"
            | "SUBSTRING"
            | "REPEAT"
            | "LEFT"
            | "RIGHT"
            | "REVERSE"
            | "REPLACE"
            | "CONCAT_WS"
            | "JSON_TEXT"
            | "JSON_FIELD_TEXT"
            | "CONCAT_OP"
            | "CONCAT"
            | "VERSION"
            | "CURRENT_DATABASE"
            | "CURRENT_SCHEMA"
            | "CURRENT_SCHEMAS"
            | "CURRENT_USER"
            | "SESSION_USER"
            | "PG_GET_USERBYID"
            | "FORMAT_TYPE"
            | "PG_GET_EXPR"
            | "PG_GET_CONSTRAINTDEF"
            | "PG_GET_INDEXDEF"
            | "PG_GET_TRIGGERDEF"
            | "OBJ_DESCRIPTION"
            | "COL_DESCRIPTION"
            | "PG_GET_SERIAL_SEQUENCE"
            | "PG_ENCODING_TO_CHAR"
            | "CURRENT_SETTING"
            | "QUOTE_IDENT"
            | "PG_ARRAY"
            | "PG_ARRAY_SUBQUERY"
            | "ARRAY_TO_STRING"
            | "PG_ARRAY_INDEX"
            | "PG_GET_STATISTICSOBJDEF_COLUMNS"
            | "STRING_AGG"
            | "STRING_AGG_DISTINCT" => Some(DataType::Text),
            "CURRENT_TIMESTAMP" | "NOW" | "DATE_TRUNC" => DataType::from_sql_name("TIMESTAMP"),
            "CURRENT_DATE" => DataType::from_sql_name("DATE"),
            "COALESCE" | "MOD" | "GREATEST" | "LEAST" => {
                fold_common_types(args.iter().map(|a| infer_expr_type(a, scope, params)))
            }
            "ROUND" => {
                let digits = match args.get(1) {
                    None => None,
                    Some(SqlExpr::Literal(Value::Int64(d))) => Some(*d),
                    Some(_) => Some(18),
                };
                args.first()
                    .and_then(|a| infer_expr_type(a, scope, params))
                    .and_then(|dt| dt.round_result(digits))
            }
            "FLOOR" | "CEIL" | "CEILING" => args
                .first()
                .and_then(|a| infer_expr_type(a, scope, params))
                .and_then(|dt| dt.round_result(None)),
            "PG_CAST_NUMERIC" => DataType::decimal(38, 0).ok(),
            "ABS" | "NULLIF" => args.first().and_then(|a| infer_expr_type(a, scope, params)),
            _ => None,
        },
        SqlExpr::Cast { data_type, .. } => Some(*data_type),
        SqlExpr::ArraySubquery(_) => Some(DataType::Text),
        SqlExpr::ScalarSubquery(sub) => match sub.items.first() {
            Some(SelectItem::Expr { expr, .. }) => infer_expr_type(expr, scope, params),
            Some(SelectItem::Agg { func, col, .. }) => {
                let input_ty = col
                    .as_ref()
                    .and_then(|c| resolve_scope_col(scope, c))
                    .map(|sc| sc.data_type);
                Some(agg_output_type(*func, input_ty))
            }
            _ => None,
        },
    }
}

/// Infers the output [`DataType`] of `expr` against a column schema + qualifier list.
pub fn infer_expr_type_in_meta(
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

/// Output [`DataType`] of an aggregate function `func` over an optional input column type.
pub fn agg_output_type(func: AggFunc, input: Option<DataType>) -> DataType {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => DataType::Int64,
        AggFunc::Avg | AggFunc::AvgDistinct => input
            .and_then(DataType::avg_type)
            .unwrap_or(DataType::Float64),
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

fn describe_table_ref(
    reader: &impl CatalogLookup,
    tref: &TableRef,
    ctes: &[(String, Vec<(String, DataType)>)],
    params: &mut [Option<DataType>],
) -> Result<Vec<ScopeCol>> {
    let qual = tref.alias.clone().unwrap_or_else(|| {
        tref.name
            .rsplit_once('.')
            .map_or_else(|| tref.name.clone(), |(_, bare)| bare.to_owned())
    });
    let apply_aliases = |mut cols: Vec<ScopeCol>| -> Result<Vec<ScopeCol>> {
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
            col.name = alias.clone();
        }
        Ok(cols)
    };
    if let Some((func_name, args)) = &tref.table_func {
        for a in args {
            infer_expr_params(a, &[], params);
        }
        let col_ty = match func_name.as_str() {
            "GENERATE_SERIES" | "PG_PARTITION_ANCESTORS" => DataType::Int64,
            _ => {
                return Err(Error::InvalidQuery {
                    message: format!("unknown table function {func_name}"),
                });
            }
        };
        let mut cols = vec![ScopeCol {
            qualifier: Some(qual.clone()),
            name: qual.clone(),
            data_type: col_ty,
        }];
        if tref.with_ordinality {
            cols.push(ScopeCol {
                qualifier: Some(qual.clone()),
                name: "ordinality".to_owned(),
                data_type: DataType::Int64,
            });
        }
        return apply_aliases(cols);
    }
    if let Some(sub) = &tref.subquery {
        let sub_cols = describe_select(reader, sub, ctes, params)?;
        let cols = sub_cols
            .into_iter()
            .map(|(name, data_type)| ScopeCol {
                qualifier: Some(qual.clone()),
                name,
                data_type,
            })
            .collect();
        return apply_aliases(cols);
    }
    if let Some((_, cte_cols)) = ctes.iter().rev().find(|(n, _)| *n == tref.name) {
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
    reader: &impl CatalogLookup,
    select: &SelectStmt,
    outer_ctes: &[(String, Vec<(String, DataType)>)],
    params: &mut [Option<DataType>],
) -> Result<Vec<(String, DataType)>> {
    let rewritten = rewrite_json_dot_paths(reader, select);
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
    let check_col_limit = |len: usize| -> Result<()> {
        if len > crate::parser::MAX_COLUMNS {
            return Err(Error::InvalidQuery {
                message: format!(
                    "query exceeds maximum column limit of {}",
                    crate::parser::MAX_COLUMNS
                ),
            });
        }
        Ok(())
    };
    if let Some(from) = &select.from {
        let cols = describe_table_ref(reader, from, &ctes, params)?;
        check_col_limit(scope.len().saturating_add(cols.len()))?;
        scope.extend(cols);
    }
    for j in &select.joins {
        let right = describe_table_ref(reader, &j.table, &ctes, params)?;
        if j.natural {
            for rc in right {
                if !scope.iter().any(|lc| lc.name == rc.name) {
                    check_col_limit(scope.len().saturating_add(1))?;
                    scope.push(rc);
                }
            }
        } else {
            check_col_limit(scope.len().saturating_add(right.len()))?;
            scope.extend(right);
        }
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

    let mut out = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        check_col_limit(out.len().saturating_add(1))?;
        match item {
            SelectItem::Wildcard => {
                check_col_limit(out.len().saturating_add(scope.len()))?;
                for sc in &scope {
                    out.push((sc.name.clone(), sc.data_type));
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for sc in &scope {
                    if sc.qualifier.as_deref() == Some(qual.as_str()) {
                        found = true;
                        check_col_limit(out.len().saturating_add(1))?;
                        out.push((sc.name.clone(), sc.data_type));
                    }
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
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
    for (_, branch) in &select.unions {
        let branch_cols = describe_select(reader, branch, &ctes, params)?;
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
            if let Some(common) = dst.1.common_type(src_ty) {
                dst.1 = common;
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
    let scope: Vec<ScopeCol> = def
        .live_columns()
        .map(|(_, col)| ScopeCol {
            qualifier: Some(def.name.clone()),
            name: col.name.clone(),
            data_type: col.data_type,
        })
        .collect();
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            infer_expr_params(expr, &scope, params);
        }
    }
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                for sc in &scope {
                    out.push((sc.name.clone(), sc.data_type));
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
                                    infer_expr_params(e, &[], &mut param_types);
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
                let mut scope = table_scope_cols(reader, table, Some(table.clone()))?;
                scope.extend(def.live_columns().map(|(_, col)| ScopeCol {
                    qualifier: Some("excluded".to_owned()),
                    name: col.name.clone(),
                    data_type: col.data_type,
                }));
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
            let scope = table_scope_cols(reader, table, Some(table.clone()))?;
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
            let scope = table_scope_cols(reader, table, Some(table.clone()))?;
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

/// Rewrites 2-part JSON dot-path references `json_col.key` to `JSON_TEXT(json_col, 'key')` when
/// `json_col` does not match any table or alias in scope and uniquely names a live `DataType::Json`
/// column (ADR-0049). Returns `None` if no rewrite is needed.
pub fn rewrite_json_dot_paths(
    reader: &impl CatalogLookup,
    select: &SelectStmt,
) -> Option<SelectStmt> {
    let from = select.from.as_ref()?;
    let mut qualifiers: Vec<String> = Vec::new();
    let mut json_cols: Vec<String> = Vec::new();
    let mut inspect_tref = |tr: &TableRef| {
        qualifiers.push(tr.alias.clone().unwrap_or_else(|| {
            tr.name
                .rsplit_once('.')
                .map_or_else(|| tr.name.clone(), |(_, tbl)| tbl.to_owned())
        }));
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
            SqlExpr::Cast {
                expr,
                data_type,
                bound,
            } => SqlExpr::Cast {
                expr: Box::new(rewrite_expr(expr, is_json_dot, rc, changed)),
                data_type: *data_type,
                bound: *bound,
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
