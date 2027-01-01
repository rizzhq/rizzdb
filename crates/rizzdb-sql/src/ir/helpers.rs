//! Binder helpers: `EmptyCatalog`, parameter inference, literal coercion, and column naming.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

/// Empty catalog stub for binding expressions against an already materialized
/// `(name, DataType)` schema without catalog table lookups.
pub struct EmptyCatalog;

impl CatalogLookup for EmptyCatalog {
    fn table_id(&self, name: &str) -> Result<TableId> {
        Err(Error::UnknownTableName {
            name: name.to_owned(),
        })
    }

    fn table_def(&self, table: TableId) -> Result<alloc::sync::Arc<TableDef>> {
        Err(Error::UnknownTable { table })
    }
}

/// Renames the leading columns of a `FROM` item; as in PostgreSQL, the list may be shorter than
/// the item's columns but not longer.
pub(super) fn apply_col_aliases(
    name: &str,
    cols: &mut [(String, DataType)],
    aliases: &[String],
) -> Result<()> {
    check_alias_count(name, cols.len(), aliases.len())?;
    for (dst, alias) in cols.iter_mut().zip(aliases.iter()) {
        dst.0 = alias.clone();
    }
    Ok(())
}

pub(super) fn check_alias_count(name: &str, available: usize, specified: usize) -> Result<()> {
    if specified > available {
        return Err(invalid(format!(
            "table {name:?} has {available} columns available but {specified} columns specified"
        )));
    }
    Ok(())
}

/// `LIMIT` / `OFFSET` may read parameters, outer columns and subqueries, but no column or
/// aggregate of its own query level, as in PostgreSQL.
// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
pub(super) fn check_count_expr(e: &TypedExpr) -> Result<()> {
    match e {
        TypedExpr::Column(c) if c.depth == 0 => {
            return Err(invalid(
                "argument of LIMIT/OFFSET must not contain variables",
            ));
        }
        TypedExpr::UnresolvedColumn(_) => {
            return Err(invalid(
                "argument of LIMIT/OFFSET must not contain variables",
            ));
        }
        TypedExpr::Agg { .. } => {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::GroupingError,
                "aggregate functions are not allowed in LIMIT/OFFSET",
            ));
        }
        TypedExpr::Window { .. } => {
            return Err(invalid("window functions are not allowed in LIMIT/OFFSET"));
        }
        _ => {}
    }
    let mut res = Ok(());
    e.for_each_child(|c| {
        if res.is_ok() {
            res = check_count_expr(c);
        }
    });
    res
}

/// Whether `name` (uppercase) is a target-list set-returning function.
#[must_use]
pub fn is_srf_func(name: &str) -> bool {
    matches!(
        name,
        "UNNEST"
            | "GENERATE_SUBSCRIPTS"
            | "GENERATE_SERIES"
            | "JSONB_ARRAY_ELEMENTS"
            | "JSON_ARRAY_ELEMENTS"
            | "JSONB_ARRAY_ELEMENTS_TEXT"
            | "JSON_ARRAY_ELEMENTS_TEXT"
            | "JSONB_OBJECT_KEYS"
            | "JSON_OBJECT_KEYS"
            | "REGEXP_MATCHES"
    )
}

/// Whether `e` contains any target-list set-returning function outside nested subqueries.
#[must_use]
pub fn contains_srf(e: &TypedExpr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        if let TypedExpr::Func { name, .. } = cur
            && is_srf_func(name)
        {
            return true;
        }
        cur.for_each_child(|c| stack.push(c));
    }
    false
}

pub(super) fn table_func_columns(
    name: &str,
    args: &[TypedExpr],
    with_ordinality: bool,
) -> Vec<(String, DataType)> {
    let mut cols = match name {
        "GENERATE_SERIES" => {
            let arg_types: Vec<Option<DataType>> = args.iter().map(TypedExpr::data_type).collect();
            vec![(
                "generate_series".to_owned(),
                DataType::generate_series_type(&arg_types),
            )]
        }
        "UNNEST" => {
            let elem_ty = args
                .first()
                .and_then(TypedExpr::describe_data_type)
                .and_then(DataType::array_elem)
                .unwrap_or(DataType::Text);
            vec![("unnest".to_owned(), elem_ty)]
        }
        "GENERATE_SUBSCRIPTS" => vec![("generate_subscripts".to_owned(), DataType::Int32)],
        "PG_PARTITION_ANCESTORS" => vec![("relid".to_owned(), DataType::Int64)],
        "JSONB_ARRAY_ELEMENTS" | "JSON_ARRAY_ELEMENTS" => {
            vec![("value".to_owned(), DataType::Json)]
        }
        "JSONB_ARRAY_ELEMENTS_TEXT" | "JSON_ARRAY_ELEMENTS_TEXT" => {
            vec![("value".to_owned(), DataType::Text)]
        }
        "JSONB_OBJECT_KEYS" | "JSON_OBJECT_KEYS" => {
            vec![(name.to_ascii_lowercase(), DataType::Text)]
        }
        "JSONB_EACH" | "JSON_EACH" => vec![
            ("key".to_owned(), DataType::Text),
            ("value".to_owned(), DataType::Json),
        ],
        "JSONB_EACH_TEXT" | "JSON_EACH_TEXT" => vec![
            ("key".to_owned(), DataType::Text),
            ("value".to_owned(), DataType::Text),
        ],
        "REGEXP_MATCHES" => vec![(
            "regexp_matches".to_owned(),
            DataType::Array(rizzdb_core::ArrayElemType::Text),
        )],
        _ => vec![(name.to_ascii_lowercase(), DataType::Text)],
    };
    if with_ordinality {
        cols.push(("ordinality".to_owned(), DataType::Int64));
    }
    cols
}

pub(super) fn set_param(params: &mut [Option<DataType>], idx: usize, ty: DataType) {
    if idx > 0
        && let Some(slot) = params.get_mut(idx - 1)
        && slot.is_none()
    {
        *slot = Some(ty);
    }
}

/// Types a bare parameter `expr` as `dt` (first assignment wins, as in [`set_param`]).
pub(super) fn param_as(expr: &mut TypedExpr, dt: DataType, params: &mut [Option<DataType>]) {
    if let TypedExpr::Param { index, ty } = expr {
        set_param(params, *index, dt);
        if *ty == ExprType::Unknown {
            *ty = ExprType::Known(dt);
        }
    }
}

/// Assigns positional parameter types from `dts` to the corresponding elements of `args`.
fn param_slice(args: &mut [TypedExpr], dts: &[DataType], params: &mut [Option<DataType>]) {
    for (a, &dt) in args.iter_mut().zip(dts) {
        param_as(a, dt, params);
    }
}

/// The parameter types a scalar function's signature implies for its bare `$n` arguments.
pub(super) fn infer_func_params(
    name: &str,
    args: &mut [TypedExpr],
    params: &mut [Option<DataType>],
) {
    let first_known = |args: &[TypedExpr]| {
        args.iter()
            .filter(|a| !is_untyped_text_literal(a))
            .find_map(TypedExpr::data_type)
            .or_else(|| args.iter().find_map(TypedExpr::data_type))
    };
    const TEXT_ARR: DataType = DataType::Array(rizzdb_core::ArrayElemType::Text);
    match name {
        "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" | "BTRIM" | "LENGTH" | "CHAR_LENGTH"
        | "POSITION" | "FTS_MATCH" | "BM25" | "INITCAP" | "TRANSLATE" | "ASCII" | "MD5"
        | "TO_DATE" | "DECODE" | "REGEXP_MATCH" | "REGEXP_MATCHES" => {
            for a in args.iter_mut() {
                param_as(a, DataType::Text, params);
            }
        }
        "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" if args.len() == 2 => {
            let (l, r) = args.split_at_mut(1);
            propagate_binary_param_types(&mut l[0], &mut r[0], params);
        }
        "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE" | "PG_IS_UNKNOWN"
        | "PG_IS_NOT_UNKNOWN" => param_slice(args, &[DataType::Bool], params),
        "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC" | "PG_IN_LIST" if args.len() >= 2 => {
            if let Some(dt) = first_known(args) {
                for a in args.iter_mut() {
                    param_as(a, dt, params);
                }
            }
        }
        "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" if args.len() >= 3 => {
            if let Some(dt) = first_known(&args[1..]) {
                for a in &mut args[1..] {
                    param_as(a, dt, params);
                }
            }
        }
        "GENERATE_SUBSCRIPTS" | "ARRAY_LENGTH" | "ARRAY_LOWER" | "ARRAY_UPPER" => {
            if let Some(rest) = args.get_mut(1..) {
                param_slice(rest, &[DataType::Int32, DataType::Bool], params);
            }
        }
        "PG_ARRAY_INDEX" => {
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Int32, params);
            }
        }
        "PG_GET_INDEXDEF" => {
            param_slice(
                args,
                &[DataType::Int64, DataType::Int32, DataType::Bool],
                params,
            );
        }
        "PG_GET_VIEWDEF" => {
            param_slice(args, &[DataType::Int64, DataType::Bool], params);
        }
        "OBJ_DESCRIPTION" => {
            param_slice(args, &[DataType::Int64, DataType::Text], params);
        }
        "COL_DESCRIPTION" => {
            param_slice(args, &[DataType::Int64, DataType::Int32], params);
        }
        "JSON_EXTRACT" | "JSON_TEXT" | "JSON_FIELD" | "JSON_FIELD_TEXT" | "JSON_INT"
        | "JSON_FLOAT" | "JSON_BOOL" | "JSONB_EXISTS" => {
            param_slice(args, &[DataType::Json, DataType::Text], params);
        }
        "JSONB_PATH_EXTRACT"
        | "JSONB_PATH_EXTRACT_TEXT"
        | "JSONB_DELETE_PATH"
        | "JSONB_EXISTS_ANY"
        | "JSONB_EXISTS_ALL" => param_slice(args, &[DataType::Json, TEXT_ARR], params),
        "JSONB_EXTRACT_PATH"
        | "JSON_EXTRACT_PATH"
        | "JSONB_EXTRACT_PATH_TEXT"
        | "JSON_EXTRACT_PATH_TEXT" => {
            param_slice(args, &[DataType::Json], params);
            for a in args.iter_mut().skip(1) {
                param_as(a, DataType::Text, params);
            }
        }
        "JSONB_SET" => {
            param_slice(
                args,
                &[DataType::Json, TEXT_ARR, DataType::Json, DataType::Bool],
                params,
            );
        }
        "JSONB_STRIP_NULLS" | "JSON_STRIP_NULLS" => {
            param_slice(args, &[DataType::Json, DataType::Bool], params);
        }
        "JSONB_TYPEOF"
        | "JSON_TYPEOF"
        | "JSONB_ARRAY_LENGTH"
        | "JSON_ARRAY_LENGTH"
        | "JSONB_ARRAY_ELEMENTS"
        | "JSON_ARRAY_ELEMENTS"
        | "JSONB_ARRAY_ELEMENTS_TEXT"
        | "JSON_ARRAY_ELEMENTS_TEXT"
        | "JSONB_OBJECT_KEYS"
        | "JSON_OBJECT_KEYS"
        | "JSONB_EACH"
        | "JSON_EACH"
        | "JSONB_EACH_TEXT"
        | "JSON_EACH_TEXT" => param_slice(args, &[DataType::Json], params),
        "FTS_MATCH_COLS" => {
            if let Some(a) = args.last_mut() {
                param_as(a, DataType::Text, params);
            }
        }
        "DATE_TRUNC" | "EXTRACT" | "DATE_PART" => {
            param_slice(args, &[DataType::Text], params);
            if let Some(a) = args.get_mut(1)
                && let Some(ts) = DataType::from_sql_name("TIMESTAMP")
            {
                param_as(a, ts, params);
            }
            if name == "DATE_TRUNC"
                && let Some(a) = args.get_mut(2)
            {
                param_as(a, DataType::Text, params);
            }
        }
        "PG_AT_TIME_ZONE" | "TO_CHAR" => {
            if let Some(a) = args.get_mut(1) {
                param_as(a, DataType::Text, params);
            }
        }
        "DATE_BIN" => {
            let ts_ty = args
                .get(1)
                .and_then(TypedExpr::data_type)
                .or_else(|| args.get(2).and_then(TypedExpr::data_type))
                .unwrap_or_else(DataType::timestamp_type);
            param_slice(args, &[DataType::Interval, ts_ty, ts_ty], params);
        }
        "MAKE_DATE" => {
            for a in args.iter_mut() {
                param_as(a, DataType::Int32, params);
            }
        }
        "MAKE_TIME" => {
            param_slice(
                args,
                &[DataType::Int32, DataType::Int32, DataType::Float64],
                params,
            );
        }
        "MAKE_INTERVAL" => {
            param_slice(
                args,
                &[
                    DataType::Int32,
                    DataType::Int32,
                    DataType::Int32,
                    DataType::Int32,
                    DataType::Int32,
                    DataType::Int32,
                    DataType::Float64,
                ],
                params,
            );
        }
        "JUSTIFY_DAYS" | "JUSTIFY_HOURS" | "JUSTIFY_INTERVAL" => {
            param_slice(args, &[DataType::Interval], params);
        }
        "PG_REGCLASS" | "PG_REGTYPE" | "TO_REGCLASS" | "TO_REGNAMESPACE" | "TO_REGTYPE"
        | "NEXTVAL" | "CURRVAL" | "FORMAT" => param_slice(args, &[DataType::Text], params),
        "SETVAL" => {
            param_slice(
                args,
                &[DataType::Text, DataType::Int64, DataType::Bool],
                params,
            );
        }
        "SPLIT_PART" => {
            param_slice(
                args,
                &[DataType::Text, DataType::Text, DataType::Int32],
                params,
            );
        }
        "LPAD" | "RPAD" => {
            param_slice(
                args,
                &[DataType::Text, DataType::Int32, DataType::Text],
                params,
            );
        }
        "CHR" => param_slice(args, &[DataType::Int32], params),
        "ENCODE" => param_slice(args, &[DataType::Bytes, DataType::Text], params),
        "TO_TIMESTAMP" => {
            let sig: &[DataType] = if args.len() == 1 {
                &[DataType::Float64]
            } else {
                &[DataType::Text, DataType::Text]
            };
            param_slice(args, sig, params);
        }
        "REGEXP_REPLACE" => {
            let sig: &[DataType] = match args.len() {
                0..=4 => &[
                    DataType::Text,
                    DataType::Text,
                    DataType::Text,
                    DataType::Text,
                ],
                5 => &[
                    DataType::Text,
                    DataType::Text,
                    DataType::Text,
                    DataType::Int32,
                    DataType::Text,
                ],
                _ => &[
                    DataType::Text,
                    DataType::Text,
                    DataType::Text,
                    DataType::Int32,
                    DataType::Int32,
                    DataType::Text,
                ],
            };
            param_slice(args, sig, params);
        }
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
            let dt = first_known(args).unwrap_or(DataType::Int64);
            for a in args.iter_mut() {
                param_as(a, dt, params);
            }
        }
        "BIT_NOT" => param_slice(args, &[DataType::Int64], params),
        "BIT_SHL" | "BIT_SHR" => param_slice(args, &[DataType::Int64, DataType::Int32], params),
        // A `$n` among the values takes their common type, as in PostgreSQL.
        "COALESCE" | "GREATEST" | "LEAST" | "NULLIF" | "MOD" => {
            params_as_common(args.iter_mut().collect(), params);
        }
        _ => {}
    }
}

/// Whether `e` is an untyped SQL string literal (`'...'`, PostgreSQL `unknown`), as distinct from
/// a typed `TEXT` column, parameter, or explicit `::text` / `TEXT '...'` cast.
pub(super) fn is_untyped_text_literal(e: &TypedExpr) -> bool {
    matches!(e, TypedExpr::Literal(Value::Text(_), _))
}

/// Parses an untyped string literal `lit` into `target` for a comparison (`ADR-0058`, `ADR-0062`),
/// raising PostgreSQL-matching input syntax (`22P02`) or range (`22003`) errors at bind time.
pub(super) fn coerce_untyped_literal_to(
    lit: &mut TypedExpr,
    target: DataType,
    catalog: &dyn CatalogLookup,
) -> Result<()> {
    if target == DataType::Text {
        return Ok(());
    }
    let TypedExpr::Literal(Value::Text(s), _) = lit else {
        return Ok(());
    };
    let parsed = match target {
        DataType::Enum(id) => {
            let def = catalog.enum_def(id).ok_or_else(|| Error::InvalidValue {
                message: format!("unknown enum type id {}", id.get()),
            })?;
            def.parse_value(s)?
        }
        DataType::Array(elem @ rizzdb_core::ArrayElemType::Enum(_)) => {
            Value::Array(rizzdb_core::ArrayVal::parse_pg_text_with_enums(
                elem,
                s,
                &rizzdb_core::TimeZone::UTC,
                &|id| catalog.enum_def(id),
            )?)
        }
        _ => target.parse_untyped_cmp_literal(s)?,
    };
    // Defer `TIMESTAMPTZ` / `TIMESTAMPTZ[]` conversion to execution so the active session
    // `TimeZone` (including across prepared statement re-executions) is honored (`docs/internals/sql-and-types.md`).
    if matches!(
        target,
        DataType::Timestamptz | DataType::Array(rizzdb_core::ArrayElemType::Timestamptz)
    ) {
        let inner = core::mem::replace(lit, TypedExpr::Literal(Value::Null, ExprType::Null));
        *lit = TypedExpr::Cast {
            expr: Box::new(inner),
            target: rizzdb_core::CastTarget::scalar(target),
        };
        return Ok(());
    }
    let ty = if target.is_array() {
        ExprType::Known(target)
    } else {
        ExprType::of_value(&parsed)
    };
    *lit = TypedExpr::Literal(parsed, ty);
    Ok(())
}

/// Checks that two typed operands are comparable under [`BinaryTypeCoercer::comparison_type`].
pub(super) fn check_comparable_pair(lhs: &TypedExpr, rhs: &TypedExpr, op: &str) -> Result<()> {
    if matches!(
        lhs,
        TypedExpr::Literal(Value::Null, ExprType::Null | ExprType::Unknown)
    ) || matches!(
        rhs,
        TypedExpr::Literal(Value::Null, ExprType::Null | ExprType::Unknown)
    ) {
        return Ok(());
    }
    if let (Some(ldt), Some(rdt)) = (lhs.data_type(), rhs.data_type())
        && rizzdb_core::BinaryTypeCoercer::comparison_type(ldt, rdt).is_none()
    {
        return Err(Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!(
                "operator does not exist: {} {op} {}",
                ldt.pg_type_name(),
                rdt.pg_type_name()
            ),
        ));
    }
    Ok(())
}

/// Rejects ordered comparison operators (`<`, `<=`, `>`, `>=`) on `Json` operands at bind time.
pub(super) fn check_ordered_json_cmp(
    lhs: &TypedExpr,
    rhs: &TypedExpr,
    ordered: bool,
) -> Result<()> {
    if ordered
        && (lhs.data_type() == Some(DataType::Json) || rhs.data_type() == Some(DataType::Json))
    {
        return Err(invalid("Json supports only = and <>"));
    }
    Ok(())
}

#[inline(never)]
pub(super) fn finish_neg(mode: BindMode, bound: TypedExpr) -> Result<TypedExpr> {
    let ty = bound.expr_type();
    if mode == BindMode::Strict
        && let ExprType::Known(dt) = ty
        && !(dt.is_numeric() || dt == DataType::Interval)
    {
        return Err(Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("operator does not exist: - {}", dt.pg_type_name()),
        ));
    }
    Ok(TypedExpr::Neg {
        expr: Box::new(bound),
        ty,
    })
}

#[inline(never)]
pub(super) fn finish_binop(
    mode: BindMode,
    op: SqlArithOp,
    mut lhs: TypedExpr,
    mut rhs: TypedExpr,
    params: &mut [Option<DataType>],
) -> Result<TypedExpr> {
    if op == SqlArithOp::Sub && lhs.data_type() == Some(DataType::Json) {
        if matches!(rhs, TypedExpr::Param { .. }) {
            param_as(&mut rhs, DataType::Text, params);
        }
        let fn_name = match rhs.data_type() {
            Some(DataType::Array(rizzdb_core::ArrayElemType::Text)) => "JSONB_DELETE_ARRAY",
            Some(DataType::Int16 | DataType::Int32 | DataType::Int64) => "JSONB_DELETE_IDX",
            Some(DataType::Text) | None => "JSONB_DELETE",
            Some(other) => {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!("operator does not exist: jsonb - {}", other.pg_type_name()),
                ));
            }
        };
        return Ok(TypedExpr::Func {
            name: fn_name.to_owned(),
            args: vec![lhs, rhs],
            ty: ExprType::Known(DataType::Json),
        });
    }
    propagate_binary_param_types(&mut lhs, &mut rhs, params);
    let lty = lhs.expr_type();
    let rty = rhs.expr_type();
    if mode == BindMode::Strict {
        for operand in [lty, rty] {
            if let ExprType::Known(dt) = operand
                && !dt.is_arith_operand()
            {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "operator does not exist: arithmetic {op:?} does not support {}",
                        dt.pg_type_name()
                    ),
                ));
            }
        }
        if let (ExprType::Known(a), ExprType::Known(b)) = (lty, rty)
            && a.arith_result(b, op.numeric_op()).is_none()
        {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::UndefinedFunction,
                format!(
                    "operator does not exist: {} {op:?} {}",
                    a.pg_type_name(),
                    b.pg_type_name()
                ),
            ));
        }
    }
    let ty = TypedExpr::infer_binop_type(op, lty, rty);
    Ok(TypedExpr::BinOp {
        op,
        lhs: Box::new(lhs),
        rhs: Box::new(rhs),
        ty,
    })
}

#[inline(never)]
pub(super) fn finish_bool_binop(
    mode: BindMode,
    is_and: bool,
    mut lhs: TypedExpr,
    mut rhs: TypedExpr,
    params: &mut [Option<DataType>],
) -> Result<TypedExpr> {
    let op = if is_and { "AND" } else { "OR" };
    param_as(&mut lhs, DataType::Bool, params);
    param_as(&mut rhs, DataType::Bool, params);
    if mode == BindMode::Strict {
        for operand in [&lhs, &rhs] {
            if let ExprType::Known(dt) = operand.expr_type()
                && dt != DataType::Bool
            {
                return Err(invalid(format!(
                    "argument of {op} must be type boolean, not type {}",
                    dt.pg_type_name()
                )));
            }
        }
    }
    Ok(if is_and {
        TypedExpr::And(Box::new(lhs), Box::new(rhs))
    } else {
        TypedExpr::Or(Box::new(lhs), Box::new(rhs))
    })
}

#[inline(never)]
pub(super) fn finish_not(
    mode: BindMode,
    mut inner: TypedExpr,
    params: &mut [Option<DataType>],
) -> Result<TypedExpr> {
    param_as(&mut inner, DataType::Bool, params);
    if mode == BindMode::Strict
        && let ExprType::Known(dt) = inner.expr_type()
        && dt != DataType::Bool
    {
        return Err(invalid(format!(
            "argument of NOT must be type boolean, not type {}",
            dt.pg_type_name()
        )));
    }
    Ok(TypedExpr::Not(Box::new(inner)))
}

/// Checks that a pattern-matching (`LIKE` / `ILIKE` / regex) operand is `Text` (or `NULL`/unknown).
pub(super) fn check_text_operand(expr: &TypedExpr, op: &str) -> Result<()> {
    if matches!(expr, TypedExpr::Literal(Value::Null, _)) {
        return Ok(());
    }
    if let Some(dt) = expr.data_type()
        && dt != DataType::Text
    {
        return Err(invalid(format!(
            "operator {op} requires text operand, found {}",
            dt.pg_type_name()
        )));
    }
    Ok(())
}

/// Narrows an integer literal (`Int64`) to a narrower integer array element type (`Int16`/`Int32`)
/// when it fits in range, matching PostgreSQL's `int4` literal typing for `int[] || 4`.
pub(super) fn narrow_int_literal_to_elem(expr: &mut TypedExpr, elem_dt: DataType) {
    if let TypedExpr::Literal(v, ty) = expr
        && let Some(n) = v.as_i64()
    {
        match elem_dt {
            DataType::Int16 => {
                if let Ok(narrow) = i16::try_from(n) {
                    *v = Value::Int16(narrow);
                    *ty = ExprType::Known(DataType::Int16);
                }
            }
            DataType::Int32 => {
                if let Ok(narrow) = i32::try_from(n) {
                    *v = Value::Int32(narrow);
                    *ty = ExprType::Known(DataType::Int32);
                }
            }
            _ => {}
        }
    }
}

/// When one side of a binary comparison is an untyped string literal and the other has a concrete
/// non-text type, parses the literal into that type.
pub(super) fn coerce_untyped_cmp_pair(
    lhs: &mut TypedExpr,
    rhs: &mut TypedExpr,
    catalog: &dyn CatalogLookup,
) -> Result<()> {
    if is_untyped_text_literal(lhs)
        && !is_untyped_text_literal(rhs)
        && let Some(dt) = rhs.data_type()
    {
        coerce_untyped_literal_to(lhs, dt, catalog)?;
    } else if is_untyped_text_literal(rhs)
        && !is_untyped_text_literal(lhs)
        && let Some(dt) = lhs.data_type()
    {
        coerce_untyped_literal_to(rhs, dt, catalog)?;
    }
    Ok(())
}

/// Parses untyped string literals in a multi-operand comparison (`IN`, `BETWEEN`, `ANY`/`ALL`)
/// into the common type of the typed operands.
pub(super) fn coerce_untyped_cmp_list(
    exprs: &mut [TypedExpr],
    catalog: &dyn CatalogLookup,
) -> Result<()> {
    let common = rizzdb_core::select_common_type_opt(
        exprs
            .iter()
            .filter(|e| !is_untyped_text_literal(e))
            .filter_map(TypedExpr::data_type)
            .map(Some),
    );
    if let Some(dt) = common
        && dt != DataType::Text
    {
        for e in exprs {
            coerce_untyped_literal_to(e, dt, catalog)?;
        }
    }
    Ok(())
}

/// Applies untyped string literal coercion to comparison-shaped scalar functions.
pub(super) fn coerce_untyped_func_cmp_literals(
    name: &str,
    args: &mut [TypedExpr],
    catalog: &dyn CatalogLookup,
) -> Result<()> {
    match name {
        "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" | "NULLIF" if args.len() == 2 => {
            let (l, r) = args.split_at_mut(1);
            coerce_untyped_cmp_pair(&mut l[0], &mut r[0], catalog)?;
        }
        "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC" | "PG_IN_LIST" if args.len() >= 2 => {
            coerce_untyped_cmp_list(args, catalog)?;
        }
        "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" if args.len() >= 3 => {
            coerce_untyped_cmp_list(&mut args[1..], catalog)?;
        }
        "JSONB_PATH_EXTRACT"
        | "JSONB_PATH_EXTRACT_TEXT"
        | "JSONB_DELETE_PATH"
        | "JSONB_EXISTS_ANY"
        | "JSONB_EXISTS_ALL"
            if args.len() == 2 =>
        {
            coerce_untyped_literal_to(&mut args[0], DataType::Json, catalog)?;
            coerce_untyped_literal_to(
                &mut args[1],
                DataType::Array(rizzdb_core::ArrayElemType::Text),
                catalog,
            )?;
        }
        "JSONB_EXISTS" if args.len() == 2 => {
            coerce_untyped_literal_to(&mut args[0], DataType::Json, catalog)?;
        }
        "JSONB_SET" if (3..=4).contains(&args.len()) => {
            coerce_untyped_literal_to(&mut args[0], DataType::Json, catalog)?;
            coerce_untyped_literal_to(
                &mut args[1],
                DataType::Array(rizzdb_core::ArrayElemType::Text),
                catalog,
            )?;
            coerce_untyped_literal_to(&mut args[2], DataType::Json, catalog)?;
            if let Some(a3) = args.get_mut(3) {
                coerce_untyped_literal_to(a3, DataType::Bool, catalog)?;
            }
        }
        "JSONB_STRIP_NULLS" | "JSON_STRIP_NULLS" if (1..=2).contains(&args.len()) => {
            coerce_untyped_literal_to(&mut args[0], DataType::Json, catalog)?;
            if let Some(a1) = args.get_mut(1) {
                coerce_untyped_literal_to(a1, DataType::Bool, catalog)?;
            }
        }
        "JSONB_TYPEOF"
        | "JSON_TYPEOF"
        | "JSONB_ARRAY_LENGTH"
        | "JSON_ARRAY_LENGTH"
        | "JSONB_EXTRACT_PATH"
        | "JSON_EXTRACT_PATH"
        | "JSONB_EXTRACT_PATH_TEXT"
        | "JSON_EXTRACT_PATH_TEXT"
        | "JSONB_ARRAY_ELEMENTS"
        | "JSON_ARRAY_ELEMENTS"
        | "JSONB_ARRAY_ELEMENTS_TEXT"
        | "JSON_ARRAY_ELEMENTS_TEXT"
        | "JSONB_OBJECT_KEYS"
        | "JSON_OBJECT_KEYS"
        | "JSONB_EACH"
        | "JSON_EACH"
        | "JSONB_EACH_TEXT"
        | "JSON_EACH_TEXT"
            if !args.is_empty() =>
        {
            coerce_untyped_literal_to(&mut args[0], DataType::Json, catalog)?;
        }
        _ => {}
    }
    Ok(())
}

/// Fails, as PostgreSQL does, when two typed result branches of `CASE`, `COALESCE`, `GREATEST`
/// or `LEAST` have no common type (untyped string literals take their siblings' type, ADR-0062):
/// a value of the expression must have the type its description states.
pub(super) fn check_branch_types<'a>(
    context: &str,
    branches: impl IntoIterator<Item = &'a TypedExpr>,
) -> Result<()> {
    let mut acc: Option<DataType> = None;
    for e in branches {
        if matches!(e, TypedExpr::Literal(Value::Text(_), _)) {
            continue;
        }
        let Some(dt) = e.data_type() else {
            continue;
        };
        acc = Some(match acc {
            None => dt,
            Some(prev) => prev.common_type(dt).ok_or_else(|| {
                Error::query_error(
                    rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    format!(
                        "{context} types {} and {} cannot be matched",
                        prev.pg_type_name(),
                        dt.pg_type_name()
                    ),
                )
            })?,
        });
    }
    Ok(())
}

/// Types each bare untyped `$n` in `exprs` as the common type of the typed ones (preferring
/// non-untyped-string-literal siblings, falling back to `Text` if all known siblings are untyped
/// string literals).
pub(super) fn params_as_common(mut exprs: Vec<&mut TypedExpr>, params: &mut [Option<DataType>]) {
    let common = rizzdb_core::select_common_type_opt(
        exprs
            .iter()
            .filter(|e| !is_untyped_text_literal(e))
            .filter_map(|e| e.data_type())
            .map(Some),
    )
    .or_else(|| {
        exprs
            .iter()
            .any(|e| is_untyped_text_literal(e))
            .then_some(DataType::Text)
    });
    if let Some(dt) = common {
        for e in &mut exprs {
            param_as(e, dt, params);
        }
    }
}

pub(super) fn propagate_binary_param_types(
    lhs: &mut TypedExpr,
    rhs: &mut TypedExpr,
    params: &mut [Option<DataType>],
) {
    if let (TypedExpr::Param { index, ty }, Some(other_dt)) = (&mut *lhs, rhs.data_type()) {
        set_param(params, *index, other_dt);
        if *ty == ExprType::Unknown {
            *ty = ExprType::Known(other_dt);
        }
    } else if let (Some(other_dt), TypedExpr::Param { index, ty }) = (lhs.data_type(), &mut *rhs) {
        set_param(params, *index, other_dt);
        if *ty == ExprType::Unknown {
            *ty = ExprType::Known(other_dt);
        }
    }
}

/// Recursively resolves column `col_idx`'s unified [`DataType`] across a [`BoundSelect`] and any
/// nested `UNION`/`VALUES` branches, ignoring untyped string literals so they can adopt a sibling
/// branch's type.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub(crate) fn bound_select_typed_col_type(bs: &BoundSelect, col_idx: usize) -> Option<DataType> {
    let first = bs
        .projections
        .get(col_idx)
        .filter(|p| !is_untyped_text_literal(&p.expr))
        .and_then(|p| p.expr.expr_type().as_data_type());
    if bs.unions.is_empty() {
        return first;
    }
    let dts = core::iter::once(first).chain(
        bs.unions
            .iter()
            .map(|ub| bound_select_typed_col_type(&ub.select, col_idx)),
    );
    rizzdb_core::select_common_type_opt(dts)
}

/// Whether column `col_idx` in `bs` or any nested `UNION` branch is an untyped string literal.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub(super) fn bound_select_has_text_lit(bs: &BoundSelect, col_idx: usize) -> bool {
    bs.projections
        .get(col_idx)
        .is_some_and(|p| is_untyped_text_literal(&p.expr))
        || bs
            .unions
            .iter()
            .any(|ub| bound_select_has_text_lit(&ub.select, col_idx))
}

/// Propagates the unified `UNION` column type `target` down into a branch's bare `$n` parameters,
/// untyped string literals, projection metadata, and `output_schema`.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub(super) fn propagate_union_col_type(
    bs: &mut BoundSelect,
    col_idx: usize,
    target: DataType,
    params: &mut [Option<DataType>],
    catalog: &dyn CatalogLookup,
) -> Result<()> {
    if let Some(proj) = bs.projections.get_mut(col_idx) {
        param_as(&mut proj.expr, target, params);
        coerce_untyped_literal_to(&mut proj.expr, target, catalog)?;
        proj.data_type = target;
    }
    if let Some((_, dt)) = bs.output_schema.get_mut(col_idx) {
        *dt = target;
    }
    for ub in &mut bs.unions {
        propagate_union_col_type(&mut ub.select, col_idx, target, params, catalog)?;
    }
    Ok(())
}

/// Recursively resolves column `col_idx`'s unified [`DataType`] across a [`BoundSelect`] and any
/// nested `UNION`/`VALUES` branches, returning `None` only when every branch yields untyped `NULL`.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub(crate) fn bound_select_col_type(bs: &BoundSelect, col_idx: usize) -> Option<DataType> {
    let first = bs
        .projections
        .get(col_idx)
        .and_then(|p| p.expr.expr_type().as_data_type());
    if bs.unions.is_empty() {
        return first;
    }
    let dts = core::iter::once(first).chain(
        bs.unions
            .iter()
            .map(|ub| bound_select_col_type(&ub.select, col_idx)),
    );
    rizzdb_core::select_common_type_opt(dts)
}

pub(super) fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

/// Strength of a PostgreSQL-style derived output column name (`FigureColnameInternal`).
pub(super) enum ColName {
    /// No intrinsic name; becomes `"?column?"` at the top level.
    None,
    /// Weak fallback (`"case"`, target type short name of a `CAST`, `"regclass"`).
    Weak(String),
    /// Explicit identifier (column, function, aggregate, `EXISTS`, `ARRAY`, or subquery output).
    Strong(String),
}

/// Derives the default unaliased output column name for an expression following PostgreSQL's
/// `FigureColname` rules (`ADR-0058`).
pub(crate) fn figure_col_name(expr: &SqlExpr, bound: Option<&TypedExpr>) -> String {
    match figure_col_name_inner(expr, bound) {
        ColName::Strong(name) | ColName::Weak(name) => name,
        ColName::None => "?column?".to_owned(),
    }
}

pub(super) fn unwrap_implicit_cast<'a>(
    expr: &SqlExpr,
    bound: Option<&'a TypedExpr>,
) -> Option<&'a TypedExpr> {
    let mut cur = bound?;
    if !matches!(expr, SqlExpr::Cast { .. }) {
        while let TypedExpr::Cast { expr: inner, .. } = cur {
            cur = inner.as_ref();
        }
    }
    Some(cur)
}

// recursion-bounded: parsed SqlExpr height is bounded by parser Limit::TreeDepth (docs/internals/sql-and-types.md)
pub(super) fn figure_col_name_inner(expr: &SqlExpr, bound: Option<&TypedExpr>) -> ColName {
    let bound = unwrap_implicit_cast(expr, bound);
    match expr {
        SqlExpr::Column(c) => ColName::Strong(c.column.clone()),
        SqlExpr::Agg { func, .. } => ColName::Strong(func.name().to_owned()),
        SqlExpr::Window(w) => ColName::Strong(w.func_name.to_ascii_lowercase()),
        SqlExpr::Exists { negated: false, .. } => ColName::Strong("exists".to_owned()),
        SqlExpr::ArraySubquery(_) => ColName::Strong("array".to_owned()),
        SqlExpr::ScalarSubquery(sub) => {
            if let Some(TypedExpr::ScalarSubquery { subquery, .. }) = bound {
                return match subquery.projections.first() {
                    Some(first) if first.name != "?column?" => ColName::Strong(first.name.clone()),
                    _ => ColName::None,
                };
            }
            match sub.items.first() {
                Some(SelectItem::Column { col, alias }) => {
                    ColName::Strong(alias.clone().unwrap_or_else(|| col.column.clone()))
                }
                Some(SelectItem::Agg { func, alias, .. }) => {
                    ColName::Strong(alias.clone().unwrap_or_else(|| func.name().to_owned()))
                }
                Some(SelectItem::Expr {
                    alias: Some(alias), ..
                }) => ColName::Strong(alias.clone()),
                Some(SelectItem::Expr { expr, alias: None }) => figure_col_name_inner(expr, None),
                _ => ColName::None,
            }
        }
        SqlExpr::Case { else_expr, .. } => {
            if let Some(else_e) = else_expr {
                let bound_else = match bound {
                    Some(TypedExpr::Case { else_expr, .. }) => else_expr.as_deref(),
                    _ => None,
                };
                if let ColName::Strong(name) = figure_col_name_inner(else_e, bound_else) {
                    return ColName::Strong(name);
                }
            }
            ColName::Weak("case".to_owned())
        }
        SqlExpr::Cast {
            expr: inner,
            target,
        } => {
            let bound_inner = match bound {
                Some(TypedExpr::Cast { expr, .. }) => Some(expr.as_ref()),
                _ => None,
            };
            if let ColName::Strong(name) = figure_col_name_inner(inner, bound_inner) {
                return ColName::Strong(name);
            }
            let col_name = match target {
                crate::parser::SqlCastTarget::Builtin(ct) => cast_target_col_name(ct).to_owned(),
                crate::parser::SqlCastTarget::UserDefined { name, .. } => {
                    rizzdb_core::split_schema_name(name).1.to_owned()
                }
            };
            ColName::Weak(col_name)
        }
        SqlExpr::Func { name, args, .. } => {
            let bound_arg0 = match bound {
                Some(TypedExpr::Func { args, .. }) => args.first(),
                _ => None,
            };
            match name.as_str() {
                "PG_ARRAY" => ColName::Strong("array".to_owned()),
                "PG_ARRAY_INDEX" => args
                    .first()
                    .map_or(ColName::None, |a| figure_col_name_inner(a, bound_arg0)),
                "PG_REGCLASS" | "PG_REGTYPE" => {
                    if let Some(a) = args.first()
                        && let ColName::Strong(s) = figure_col_name_inner(a, bound_arg0)
                    {
                        return ColName::Strong(s);
                    }
                    ColName::Weak(if name == "PG_REGCLASS" {
                        "regclass".to_owned()
                    } else {
                        "regtype".to_owned()
                    })
                }
                "STRING_AGG_DISTINCT" => ColName::Strong("string_agg".to_owned()),
                "TRIM" => ColName::Strong("btrim".to_owned()),
                "PG_IS_TRUE"
                | "PG_IS_NOT_TRUE"
                | "PG_IS_FALSE"
                | "PG_IS_NOT_FALSE"
                | "PG_IS_UNKNOWN"
                | "PG_IS_NOT_UNKNOWN"
                | "IS_DISTINCT_FROM"
                | "IS_NOT_DISTINCT_FROM"
                | "PG_LIKE_ESCAPE"
                | "PG_ILIKE_ESCAPE"
                | "PG_REGEX_MATCH"
                | "PG_REGEX_IMATCH"
                | "PG_CMP_ANY_ARRAY"
                | "PG_CMP_ALL_ARRAY"
                | "PG_CMP_ANY_LIST"
                | "PG_CMP_ALL_LIST"
                | "PG_BETWEEN"
                | "PG_BETWEEN_SYMMETRIC"
                | "PG_IN_LIST"
                | "CONCAT_OP"
                | "JSON_EXTRACT"
                | "JSON_FIELD"
                | "JSON_FIELD_TEXT"
                | "BIT_AND"
                | "BIT_OR"
                | "BIT_XOR"
                | "BIT_NOT"
                | "BIT_SHL"
                | "BIT_SHR"
                | "FTS_MATCH_COLS" => ColName::None,
                "JSON_TEXT" => {
                    if matches!(bound, Some(TypedExpr::Column(_)))
                        && let [SqlExpr::Column(_), SqlExpr::Literal(Value::Text(col))] =
                            args.as_slice()
                    {
                        ColName::Strong(col.to_string())
                    } else {
                        ColName::None
                    }
                }
                other => ColName::Strong(other.to_ascii_lowercase()),
            }
        }
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Cmp(_, _, _)
        | SqlExpr::And(_, _)
        | SqlExpr::Or(_, _)
        | SqlExpr::Not(_)
        | SqlExpr::IsNull(_)
        | SqlExpr::IsNotNull(_)
        | SqlExpr::Row(_)
        | SqlExpr::Like { .. }
        | SqlExpr::BinOp(_, _, _)
        | SqlExpr::Neg(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { negated: true, .. } => ColName::None,
    }
}

// recursion-bounded: CastTarget::Array nesting is bounded by parser Limit::ExprDepth
pub(super) fn cast_target_col_name(target: &CastTarget) -> &'static str {
    match target {
        CastTarget::UnboundedNumeric => "numeric",
        CastTarget::Array(elem) => cast_target_col_name(elem),
        CastTarget::Scalar { data_type, bound } => match bound {
            Some(rizzdb_core::ColumnTypeBound::Varchar(_)) => "varchar",
            Some(rizzdb_core::ColumnTypeBound::Char(_)) => "bpchar",
            None => data_type.pg_short_name(),
        },
    }
}

/// Whether `select` references a table or CTE named `target` anywhere inside its `FROM`, `JOIN`,
/// set-operation branches, nested CTEs, or expression subqueries.
// recursion-bounded: parsed SelectStmt nesting is bounded by parser Limit::ExprDepth / DepthBudget
pub(super) fn select_references_table(select: &SelectStmt, target: &str) -> bool {
    // A nested CTE with the same name shadows `target` inside this query.
    if select
        .ctes
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(target))
    {
        return false;
    }
    if select
        .ctes
        .iter()
        .any(|c| select_references_table(&c.query, target))
    {
        return true;
    }
    if select
        .from
        .as_ref()
        .is_some_and(|tr| table_ref_references_table(tr, target))
    {
        return true;
    }
    if select
        .joins
        .iter()
        .any(|j| table_ref_references_table(&j.table, target))
    {
        return true;
    }
    if select
        .joins
        .iter()
        .filter_map(|j| j.on.as_ref())
        .any(|e| expr_references_table(e, target))
    {
        return true;
    }
    if select.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => expr_references_table(expr, target),
        SelectItem::Wildcard(_)
        | SelectItem::QualifiedWildcard(_, _)
        | SelectItem::Column { .. }
        | SelectItem::Agg { .. } => false,
    }) {
        return true;
    }
    if select
        .filter
        .as_ref()
        .is_some_and(|e| expr_references_table(e, target))
        || select
            .having
            .as_ref()
            .is_some_and(|e| expr_references_table(e, target))
        || select
            .group_by
            .iter()
            .any(|e| expr_references_table(e, target))
        || select
            .distinct_on
            .iter()
            .any(|e| expr_references_table(e, target))
        || select
            .limit_expr
            .as_ref()
            .is_some_and(|e| expr_references_table(e, target))
        || select
            .offset_expr
            .as_ref()
            .is_some_and(|e| expr_references_table(e, target))
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_references_table(e, target),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => false,
        })
    {
        return true;
    }
    select
        .unions
        .iter()
        .any(|(_, _, b)| select_references_table(b, target))
}

// recursion-bounded: parsed TableRef nesting is bounded by parser Limit::ExprDepth / DepthBudget
pub(super) fn table_ref_references_table(tr: &TableRef, target: &str) -> bool {
    if let Some(sub) = &tr.subquery {
        return select_references_table(sub, target);
    }
    if let Some((_, args)) = &tr.table_func {
        return args.iter().any(|a| expr_references_table(a, target));
    }
    tr.name.eq_ignore_ascii_case(target)
}

// recursion-bounded: parsed SqlExpr height is bounded by parser Limit::TreeDepth / DepthBudget
pub(super) fn expr_references_table(e: &SqlExpr, target: &str) -> bool {
    match e {
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_references_table(expr, target) || select_references_table(subquery, target)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_references_table(subquery, target),
        _ => {
            let mut found = false;
            e.for_each_child(|c| {
                if !found && expr_references_table(c, target) {
                    found = true;
                }
            });
            found
        }
    }
}

/// Extracts a literal sequence name from the first argument of `NEXTVAL`/`CURRVAL`/`SETVAL`
/// (accepting both `'seq'` and `'seq'::regclass`).
// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
pub(super) fn extract_sequence_arg_name(arg: Option<&TypedExpr>) -> Option<String> {
    match arg? {
        TypedExpr::Literal(Value::Text(s), _) => Some(s.to_string()),
        TypedExpr::Func { name, args, .. } if name == "PG_REGCLASS" => {
            extract_sequence_arg_name(args.first())
        }
        TypedExpr::Cast { expr, .. } => extract_sequence_arg_name(Some(expr)),
        _ => None,
    }
}

pub(super) fn is_synthetic_qualifier(q: &str) -> bool {
    q.is_empty() || q.starts_with("__derived_") || q.starts_with("__set_branch")
}

pub(super) fn format_qualified_entry(entry: &ScopeEntry) -> String {
    match entry
        .qualifier
        .as_deref()
        .filter(|q| !is_synthetic_qualifier(q))
    {
        Some(q) => crate::quote_qualified_ident(q, &entry.name),
        None => crate::quote_sql_ident(&entry.name),
    }
}

/// Returns `true` when `entry` can be safely referenced by name in expanded view SQL without
/// triggering ambiguity on re-bind (e.g., an unaliased derived table whose unqualified column
/// collides with another column in scope, or duplicate column names inside a derived table).
pub(super) fn entry_ref_is_unambiguous(scope: &BindScope, entry: &ScopeEntry) -> bool {
    let name_lower = entry.name.to_ascii_lowercase();
    let qual = entry
        .qualifier
        .as_deref()
        .filter(|q| !is_synthetic_qualifier(q));
    match qual {
        Some(q) => {
            let q_lower = q.to_ascii_lowercase();
            let count = scope
                .entries
                .iter()
                .filter(|e| {
                    e.name.eq_ignore_ascii_case(&name_lower)
                        && e.qualifier
                            .as_deref()
                            .is_some_and(|eq| eq.eq_ignore_ascii_case(&q_lower))
                })
                .count();
            count == 1
        }
        None => {
            let count = scope
                .entries
                .iter()
                .filter(|e| e.name.eq_ignore_ascii_case(&name_lower))
                .count();
            count == 1
        }
    }
}

pub(super) fn format_expanded_entry(scope: &BindScope, entry: &ScopeEntry) -> Option<String> {
    if !entry_ref_is_unambiguous(scope, entry) {
        return None;
    }
    if entry.coalesce_with.is_empty() {
        return Some(format_qualified_entry(entry));
    }
    let mut parts = Vec::with_capacity(1 + entry.coalesce_with.len());
    parts.push(format_qualified_entry(entry));
    for b in &entry.coalesce_with {
        if let Some(partner) = scope.entries.get(b.slot.0) {
            if !entry_ref_is_unambiguous(scope, partner) {
                return None;
            }
            parts.push(format_qualified_entry(partner));
        }
    }
    Some(format!(
        "COALESCE({}) AS {}",
        parts.join(", "),
        crate::quote_sql_ident(&entry.name)
    ))
}
