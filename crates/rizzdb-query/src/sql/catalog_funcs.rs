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

fn parse_oid_arg(v: &Value, fn_name: &str) -> Result<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        v if v.as_i64().is_some() => Ok(v.as_i64()),
        Value::Text(s) => rizzdb_core::DataType::parse_pg_int(s).map(Some),
        other => Err(rizzdb_core::Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("{fn_name} requires oid/integer argument, found {other:?}"),
        )),
    }
}

fn parse_int32_arg(v: &Value, fn_name: &str) -> Result<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        v if v.as_i64().is_some() => Ok(v.as_i64()),
        Value::Text(s) => rizzdb_core::DataType::parse_pg_int(s).and_then(|n| {
            i32::try_from(n)
                .map(|i| Some(i64::from(i)))
                .map_err(|_| rizzdb_core::Error::NumericOverflow)
        }),
        other => Err(rizzdb_core::Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("{fn_name} requires integer argument, found {other:?}"),
        )),
    }
}

fn parse_bool_arg(v: &Value, fn_name: &str) -> Result<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        Value::Text(s) => rizzdb_core::DataType::parse_pg_bool(s).map(Some),
        other => Err(rizzdb_core::Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("{fn_name} requires boolean argument, found {other:?}"),
        )),
    }
}

fn catalog_func(name: &str, args: &[Value], snap: Option<&CatalogFnSnapshot>) -> Result<Value> {
    let regclass_oid = |name: &str| snap.and_then(|s| s.regclass_oid(name));
    let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
    match name {
        "PG_GET_CONSTRAINTDEF" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("PG_GET_CONSTRAINTDEF requires 1 or 2 arguments"));
            }
            let oid = parse_oid_arg(&eval(&args[0])?, "PG_GET_CONSTRAINTDEF")?;
            let pretty = match args.get(1) {
                Some(a1) => parse_bool_arg(&eval(a1)?, "PG_GET_CONSTRAINTDEF")?,
                None => Some(false),
            };
            let (Some(oid), Some(_)) = (oid, pretty) else {
                return Ok(Value::Null);
            };
            Ok(snap
                .and_then(|s| s.constraintdef(oid))
                .map_or(Value::Null, |s| Value::text(&s)))
        }
        "PG_GET_INDEXDEF" => {
            if !(1..=3).contains(&args.len()) {
                return Err(invalid("PG_GET_INDEXDEF requires 1 to 3 arguments"));
            }
            let oid = parse_oid_arg(&eval(&args[0])?, "PG_GET_INDEXDEF")?;
            let col_no = match args.get(1) {
                Some(a) => parse_int32_arg(&eval(a)?, "PG_GET_INDEXDEF")?,
                None => Some(0),
            };
            let pretty = match args.get(2) {
                Some(a2) => parse_bool_arg(&eval(a2)?, "PG_GET_INDEXDEF")?,
                None => Some(false),
            };
            let (Some(oid), Some(col_no), Some(_)) = (oid, col_no, pretty) else {
                return Ok(Value::Null);
            };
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
        "PG_GET_VIEWDEF" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("PG_GET_VIEWDEF requires 1 or 2 arguments"));
            }
            let oid = parse_oid_arg(&eval(&args[0])?, "PG_GET_VIEWDEF")?;
            let second_is_null = match args.get(1) {
                None => false,
                Some(a1) => match eval(a1)? {
                    Value::Null => true,
                    Value::Bool(_) => false,
                    v if v.as_i64().is_some() => false,
                    other => {
                        return Err(rizzdb_core::Error::query_error(
                            rizzdb_core::QueryErrorKind::UndefinedFunction,
                            format!(
                                "PG_GET_VIEWDEF second argument must be boolean or integer, found {other:?}"
                            ),
                        ));
                    }
                },
            };
            if second_is_null {
                return Ok(Value::Null);
            }
            let Some(oid) = oid else {
                return Ok(Value::Null);
            };
            Ok(snap
                .and_then(|s| s.viewdef(oid))
                .map_or(Value::Null, |s| Value::text(&s)))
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
                other => {
                    let formatted = other
                        .try_format_text_with_enums(&rizzdb_core::TimeZone::UTC, &|id| {
                            snap.and_then(|s| s.enum_def(id))
                        })?
                        .unwrap_or_default();
                    Ok(Value::text(&formatted))
                }
            }
        }
        "PG_REGTYPE" => {
            if args.len() != 1 {
                return Err(invalid("PG_REGTYPE requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                v if v.as_i64().is_some() => {
                    let oid = v.as_i64().expect("checked integer");
                    let formatted = snap
                        .and_then(|s| s.regtype(oid))
                        .or_else(|| super::pg_catalog::builtin_regtype_name(oid).map(str::to_owned))
                        .unwrap_or_else(|| oid.to_string());
                    Ok(Value::text(&formatted))
                }
                Value::Text(s) => {
                    let trimmed = s.trim();
                    if let Ok(oid) = trimmed.parse::<i64>() {
                        return Ok(Value::Int64(oid));
                    }
                    let oid = snap
                        .and_then(|sn| sn.regtype_oid(trimmed))
                        .or_else(|| super::pg_catalog::builtin_regtype_oid(trimmed));
                    oid.map(Value::Int64).ok_or_else(|| {
                        rizzdb_core::Error::query_error(
                            rizzdb_core::QueryErrorKind::UndefinedObject,
                            format!("type \"{trimmed}\" does not exist"),
                        )
                    })
                }
                other => {
                    let formatted = other
                        .try_format_text_with_enums(&rizzdb_core::TimeZone::UTC, &|id| {
                            snap.and_then(|s| s.enum_def(id))
                        })?
                        .unwrap_or_default();
                    Ok(Value::text(&formatted))
                }
            }
        }
        "TO_REGCLASS" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGCLASS requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            Ok(regclass_oid(s.trim())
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
            let oid = snap.and_then(|sn| sn.namespace_oid_of(&s)).or_else(|| {
                match s.trim().trim_matches('"').to_ascii_lowercase().as_str() {
                    "pg_catalog" => Some(super::pg_catalog::OID_NS_PG_CATALOG),
                    "public" => Some(super::pg_catalog::OID_NS_PUBLIC),
                    "information_schema" => Some(super::pg_catalog::OID_NS_INFO_SCHEMA),
                    _ => None,
                }
            });
            Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
        }
        "TO_REGTYPE" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGTYPE requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            let trimmed = s.trim();
            if let Ok(oid) = trimmed.parse::<u32>() {
                return Ok(Value::Int64(i64::from(oid)));
            }
            let oid = snap
                .and_then(|sn| sn.regtype_oid(trimmed))
                .or_else(|| super::pg_catalog::builtin_regtype_oid(trimmed));
            Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
        }
        "CURRENT_SCHEMA" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_SCHEMA takes no arguments"));
            }
            Ok(match snap {
                Some(sn) => sn.current_schema().map_or(Value::Null, |s| Value::text(&s)),
                None => Value::text("public"),
            })
        }
        "CURRENT_SCHEMAS" => {
            if args.len() != 1 {
                return Err(invalid("CURRENT_SCHEMAS requires 1 argument"));
            }
            let include_implicit = match eval(&args[0])? {
                Value::Bool(b) => b,
                Value::Null => return Ok(Value::Null),
                _ => return Err(invalid("CURRENT_SCHEMAS requires boolean argument")),
            };
            let list = match snap {
                Some(sn) => sn.current_schemas(include_implicit),
                None => {
                    if include_implicit {
                        vec!["pg_catalog".to_owned(), "public".to_owned()]
                    } else {
                        vec!["public".to_owned()]
                    }
                }
            };
            let vals: Vec<Value> = list.iter().map(|s| Value::text(s)).collect();
            let arr = rizzdb_core::ArrayVal::from_1d(rizzdb_core::ArrayElemType::Text, &vals)?;
            Ok(Value::Array(arr))
        }
        "PG_TABLE_IS_VISIBLE" => {
            if args.len() != 1 {
                return Err(invalid("PG_TABLE_IS_VISIBLE requires 1 argument"));
            }
            let Some(oid) = parse_oid_arg(&eval(&args[0])?, "PG_TABLE_IS_VISIBLE")? else {
                return Ok(Value::Null);
            };
            Ok(Value::Bool(snap.is_none_or(|sn| sn.is_rel_visible(oid))))
        }
        "PG_GET_SERIAL_SEQUENCE" => {
            if args.len() != 2 {
                return Err(invalid("PG_GET_SERIAL_SEQUENCE requires 2 arguments"));
            }
            let (Value::Text(tbl), Value::Text(col)) = (eval(&args[0])?, eval(&args[1])?) else {
                return Ok(Value::Null);
            };
            Ok(snap
                .and_then(|sn| sn.serial_sequence(&tbl, &col))
                .map_or(Value::Null, |s| Value::text(&s)))
        }
        "NEXTVAL" => {
            if args.len() != 1 {
                return Err(invalid("NEXTVAL requires 1 argument"));
            }
            let sn = snap.ok_or_else(|| invalid("NEXTVAL requires an active catalog snapshot"))?;
            if sn.is_read_only() {
                return Err(rizzdb_core::Error::ReadOnlyTransaction);
            }
            let seq_key = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Text(s) => sn.resolve_sequence_key(&s).ok_or_else(|| {
                    rizzdb_core::Error::UnknownTableName {
                        name: s.to_string(),
                    }
                })?,
                v if v.as_i64().is_some() => {
                    let oid = v.as_i64().expect("checked integer");
                    sn.sequence_key_by_oid(oid).ok_or_else(|| {
                        rizzdb_core::Error::UnknownTableName {
                            name: oid.to_string(),
                        }
                    })?
                }
                other => {
                    return Err(invalid(format!(
                        "NEXTVAL requires regclass/text argument, found {other:?}"
                    )));
                }
            };
            let acc = sn
                .seq_accessor()
                .ok_or_else(|| invalid("NEXTVAL requires a transaction-backed session"))?;
            let val = acc.advance(&seq_key)?;
            if let Ok(mut st) = sn.seq_state().lock() {
                st.record(&seq_key, val);
            }
            Ok(Value::Int64(val))
        }
        "CURRVAL" => {
            if args.len() != 1 {
                return Err(invalid("CURRVAL requires 1 argument"));
            }
            let sn = snap.ok_or_else(|| invalid("CURRVAL requires an active catalog snapshot"))?;
            let (display_name, seq_key) = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Text(s) => {
                    let key = sn.resolve_sequence_key(&s).ok_or_else(|| {
                        rizzdb_core::Error::UnknownTableName {
                            name: s.to_string(),
                        }
                    })?;
                    (s.to_string(), key)
                }
                v if v.as_i64().is_some() => {
                    let oid = v.as_i64().expect("checked integer");
                    let key = sn.sequence_key_by_oid(oid).ok_or_else(|| {
                        rizzdb_core::Error::UnknownTableName {
                            name: oid.to_string(),
                        }
                    })?;
                    let disp = sn.regclass(oid).unwrap_or_else(|| key.display_sql());
                    (disp, key)
                }
                other => {
                    return Err(invalid(format!(
                        "CURRVAL requires regclass/text argument, found {other:?}"
                    )));
                }
            };
            let st = sn.seq_state().lock().unwrap_or_else(|e| e.into_inner());
            st.currval(&seq_key).map(Value::Int64).ok_or_else(|| {
                rizzdb_core::Error::query_error(
                    rizzdb_core::QueryErrorKind::ObjectNotInPrerequisiteState,
                    format!(
                        "currval of sequence \"{display_name}\" is not yet defined in this session"
                    ),
                )
            })
        }
        "LASTVAL" => {
            if !args.is_empty() {
                return Err(invalid("LASTVAL takes no arguments"));
            }
            let sn = snap.ok_or_else(|| invalid("LASTVAL requires an active catalog snapshot"))?;
            let st = sn.seq_state().lock().unwrap_or_else(|e| e.into_inner());
            st.lastval().map(Value::Int64).ok_or_else(|| {
                rizzdb_core::Error::query_error(
                    rizzdb_core::QueryErrorKind::ObjectNotInPrerequisiteState,
                    "lastval is not yet defined in this session",
                )
            })
        }
        "SETVAL" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("SETVAL requires 2 or 3 arguments"));
            }
            let sn = snap.ok_or_else(|| invalid("SETVAL requires an active catalog snapshot"))?;
            if sn.is_read_only() {
                return Err(rizzdb_core::Error::ReadOnlyTransaction);
            }
            let seq_key = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Text(s) => sn.resolve_sequence_key(&s).ok_or_else(|| {
                    rizzdb_core::Error::UnknownTableName {
                        name: s.to_string(),
                    }
                })?,
                v if v.as_i64().is_some() => {
                    let oid = v.as_i64().expect("checked integer");
                    sn.sequence_key_by_oid(oid).ok_or_else(|| {
                        rizzdb_core::Error::UnknownTableName {
                            name: oid.to_string(),
                        }
                    })?
                }
                other => {
                    return Err(invalid(format!(
                        "SETVAL requires regclass/text first argument, found {other:?}"
                    )));
                }
            };
            let val = match eval(&args[1])? {
                Value::Null => return Ok(Value::Null),
                v if v.as_i64().is_some() => v.as_i64().expect("checked integer"),
                other => {
                    return Err(invalid(format!(
                        "SETVAL value must be integer, found {other:?}"
                    )));
                }
            };
            let is_called = match args.get(2) {
                None => true,
                Some(a) => match eval(a)? {
                    Value::Null => return Ok(Value::Null),
                    Value::Bool(b) => b,
                    other => {
                        return Err(rizzdb_core::Error::query_error(
                            rizzdb_core::QueryErrorKind::DatatypeMismatch,
                            format!("SETVAL third argument must be boolean, found {other:?}"),
                        ));
                    }
                },
            };
            let acc = sn
                .seq_accessor()
                .ok_or_else(|| invalid("SETVAL requires a transaction-backed session"))?;
            let res = acc.set_value(&seq_key, val, is_called)?;
            if is_called && let Ok(mut st) = sn.seq_state().lock() {
                st.record(&seq_key, res);
            }
            Ok(Value::Int64(res))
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
        "OBJ_DESCRIPTION" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("OBJ_DESCRIPTION requires 1 or 2 arguments"));
            }
            let oid = parse_oid_arg(&eval(&args[0])?, "OBJ_DESCRIPTION")?;
            let catalog_name = match args.get(1) {
                Some(a) => match eval(a)? {
                    Value::Null => None,
                    Value::Text(s) => Some(s.to_string()),
                    other => {
                        return Err(rizzdb_core::Error::query_error(
                            rizzdb_core::QueryErrorKind::UndefinedFunction,
                            format!(
                                "OBJ_DESCRIPTION catalog argument must be text, found {other:?}"
                            ),
                        ));
                    }
                },
                None => None,
            };
            let Some(oid) = oid else {
                return Ok(Value::Null);
            };
            if args.len() == 2 && catalog_name.is_none() {
                return Ok(Value::Null);
            }
            Ok(snap
                .and_then(|s| s.obj_description(oid, catalog_name.as_deref()))
                .map_or(Value::Null, |d| Value::text(&d)))
        }
        "COL_DESCRIPTION" => {
            if args.len() != 2 {
                return Err(invalid("COL_DESCRIPTION requires 2 arguments"));
            }
            let oid = parse_oid_arg(&eval(&args[0])?, "COL_DESCRIPTION")?;
            let attnum = parse_int32_arg(&eval(&args[1])?, "COL_DESCRIPTION")?;
            let (Some(oid), Some(attnum)) = (oid, attnum) else {
                return Ok(Value::Null);
            };
            Ok(snap
                .and_then(|s| s.col_description(oid, attnum))
                .map_or(Value::Null, |d| Value::text(&d)))
        }
        _ => Err(rizzdb_core::Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("unknown scalar function {name:?}"),
        )),
    }
}
