//! The scalar functions that read the system catalog, which stay with the old engine; every
//! other function is `rizzdb_exec::funcs` (one implementation for both engines).

use rizzdb_core::{Result, Value};

use super::expr_eval::invalid;

use super::pg_catalog::CatalogFnSnapshot;

/// The catalog-reading functions without a catalog snapshot (in `DEFAULT` and `CHECK`
/// expressions); `None` for any other name.
pub(super) fn eval_catalog_func(name: &str, args: &[Value]) -> Option<Result<Value>> {
    rizzdb_exec::funcs::CATALOG_FUNCTIONS
        .contains(&name)
        .then(|| catalog_func(name, args, None))
}

/// The catalog-reading functions over `snap`, for the new engine's query context.
pub(super) fn snapshot_funcs(
    snap: CatalogFnSnapshot,
) -> std::sync::Arc<rizzdb_exec::ctx::CatalogFuncs> {
    std::sync::Arc::new(move |name: &str, args: &[Value]| {
        rizzdb_exec::funcs::CATALOG_FUNCTIONS
            .contains(&name)
            .then(|| catalog_func(name, args, Some(&snap)))
    })
}

fn catalog_func(name: &str, args: &[Value], snap: Option<&CatalogFnSnapshot>) -> Result<Value> {
    let regclass_oid = |name: &str| snap.and_then(|s| s.regclass_oid(name));
    let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
    match name {
        "PG_GET_CONSTRAINTDEF" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("PG_GET_CONSTRAINTDEF requires 1 or 2 arguments"));
            }
            let oid = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                Value::Text(s) => s.parse::<i64>().unwrap_or(0),
                _ => return Ok(Value::Null),
            };
            if let Some(a1) = args.get(1) {
                let _ = eval(a1)?;
            }
            Ok(snap
                .and_then(|s| s.constraintdef(oid))
                .map_or(Value::Null, |s| Value::text(&s)))
        }
        "PG_GET_INDEXDEF" => {
            if !(1..=3).contains(&args.len()) {
                return Err(invalid("PG_GET_INDEXDEF requires 1 to 3 arguments"));
            }
            let oid = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                Value::Text(s) => s.parse::<i64>().unwrap_or(0),
                _ => return Ok(Value::Null),
            };
            let col_no = match args.get(1) {
                Some(a) => match eval(a)? {
                    Value::Null => return Ok(Value::Null),
                    v => v.as_i64().unwrap_or(0),
                },
                None => 0,
            };
            if let Some(a2) = args.get(2) {
                let _ = eval(a2)?;
            }
            if col_no > 0 {
                Ok(snap
                    .and_then(|s| s.indexdef_col(oid, col_no as usize))
                    .map_or(Value::Null, |s| Value::text(&s)))
            } else {
                Ok(snap
                    .and_then(|s| s.indexdef(oid))
                    .map_or(Value::Null, |s| Value::text(&s)))
            }
        }
        "PG_REGCLASS" => {
            if args.len() != 1 {
                return Err(invalid("PG_REGCLASS requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                // `oid::regclass` formats as relation name (regclassout).
                v if v.as_i64().is_some() => {
                    let oid = v.as_i64().expect("checked integer");
                    Ok(Value::text(
                        &snap
                            .and_then(|s| s.regclass(oid))
                            .unwrap_or_else(|| oid.to_string()),
                    ))
                }
                // `'100001'::regclass` or `'users'::regclass` resolves to OID (regclassin).
                Value::Text(s) => {
                    let trimmed = s.trim();
                    if let Ok(oid) = trimmed.parse::<i64>() {
                        return Ok(Value::Int64(oid));
                    }
                    // regclassin: a name that names no relation fails (SQLSTATE 42P01),
                    // so the value always has the type the cast states.
                    regclass_oid(trimmed).map(Value::Int64).ok_or_else(|| {
                        rizzdb_core::Error::UnknownTableName {
                            name: trimmed.to_owned(),
                        }
                    })
                }
                other => Ok(Value::text(&other.format_text().unwrap_or_default())),
            }
        }
        "TO_REGCLASS" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGCLASS requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            Ok(regclass_oid(s.trim().trim_matches('"'))
                .map(Value::Int64)
                .unwrap_or(Value::Null))
        }
        "TO_REGNAMESPACE" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGNAMESPACE requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            let oid = match s.trim().trim_matches('"').to_ascii_lowercase().as_str() {
                "pg_catalog" => Some(super::pg_catalog::OID_NS_PG_CATALOG),
                "public" => Some(super::pg_catalog::OID_NS_PUBLIC),
                "information_schema" => Some(super::pg_catalog::OID_NS_INFO_SCHEMA),
                _ => None,
            };
            Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
        }
        "PG_PARTITION_ANCESTORS" => {
            if args.len() != 1 {
                return Err(invalid("PG_PARTITION_ANCESTORS requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                v if v.as_i64().is_some() => Ok(Value::Int64(v.as_i64().expect("checked integer"))),
                Value::Text(s) => {
                    let trimmed = s.trim();
                    if let Ok(oid) = trimmed.parse::<i64>() {
                        Ok(Value::Int64(oid))
                    } else {
                        Ok(regclass_oid(trimmed)
                            .map(Value::Int64)
                            .unwrap_or(Value::Null))
                    }
                }
                _ => Ok(Value::Null),
            }
        }
        _ => Err(invalid(format!("unknown scalar function {name:?}"))),
    }
}
