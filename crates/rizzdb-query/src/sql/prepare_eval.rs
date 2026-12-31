//! SQL `PREPARE` parameter-type resolution and `EXECUTE` argument evaluation.

use rizzdb_core::{DataType, Result, TimeZone, Value};
use rizzdb_sql::{ExecuteArg, SqlTypeName};
use rizzdb_txn::Txn;

use super::catalog_funcs::snapshot_funcs;
use super::enums::resolve_sql_type_name;
use super::pg_catalog::{CatalogFnSnapshot, CatalogReader};
use crate::reader::ReaderCatalog;

/// Resolves declared SQL parameter type names from `PREPARE name (t1, t2, ...) AS ...`
/// against `txn`'s active `search_path` (`None` preserves SQL `UNKNOWN` for type inference).
pub fn resolve_prepare_param_types(
    txn: &Txn<'_>,
    types: &[Option<SqlTypeName>],
) -> Result<Vec<Option<DataType>>> {
    let mut out = Vec::with_capacity(types.len());
    for ty in types {
        match ty {
            Some(sql_ty) => out.push(Some(resolve_sql_type_name(txn, sql_ty)?)),
            None => out.push(None),
        }
    }
    Ok(out)
}

/// Binds, evaluates, and coerces SQL `EXECUTE name (arg1, arg2, ...)` parameter expressions
/// against `expected_types` inside `txn` (using `txn.statement()` for clock/budget/cancel and
/// catalog functions for expressions like `now()` or `nextval(...)`).
pub fn eval_execute_params(
    txn: &Txn<'_>,
    args: &[ExecuteArg],
    expected_types: &[DataType],
    tz: &TimeZone,
) -> Result<Vec<Value>> {
    if args.is_empty() {
        return Ok(Vec::new());
    }
    let cat_reader = CatalogReader::new(txn);
    let catalog = ReaderCatalog(&cat_reader);
    let snap = CatalogFnSnapshot::of(txn);
    let catalog_funcs = snapshot_funcs(snap);
    let ctx = rizzdb_exec::ctx::QueryCtx::over(txn.statement())
        .with_clock(crate::budget::system_utc_micros);
    let env = rizzdb_exec::expr::Env {
        params: rizzdb_exec::expr::EnvRef::Borrowed(&[]),
        rc: &ctx,
        catalog_funcs: Some(catalog_funcs.as_ref()),
        scans: &[],
        cte_tables: None,
    };
    let mut out = Vec::with_capacity(args.len());
    for (arg, &target) in args.iter().zip(expected_types.iter()) {
        if arg.is_null_literal() {
            out.push(Value::Null);
            continue;
        }
        if let Some(raw_text) = arg.as_untyped_text_literal()
            && target != DataType::Text
        {
            out.push(target.parse_pg_text_param_with_enums(raw_text, tz, &|id| txn.enum_def(id))?);
            continue;
        }
        let typed = arg.bind(&catalog, target)?;
        let val = rizzdb_exec::expr::eval_row(&typed, &[], &[], &env)?;
        let coerced = val.coerce_for_param_with_enums(target, tz, &|id| txn.enum_def(id))?;
        out.push(coerced);
    }
    Ok(out)
}
