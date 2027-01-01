//! Built-in PostgreSQL `ENUM` introspection functions: `enum_first`, `enum_last`, `enum_range`
//! (`docs/internals/sql-and-types.md`).

use rizzdb_core::ctx::Resources;
use rizzdb_core::{ArrayElemType, ArrayVal, EnumTypeId, EnumVal, Error, Result, Value};

use super::invalid;

fn resolve_enum_id(arg: &Value) -> Result<EnumTypeId> {
    let raw = arg
        .as_i64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| invalid("enum introspection function requires a valid enum type id"))?;
    Ok(EnumTypeId::new(raw))
}

fn lookup_enum(rc: &dyn Resources, id: EnumTypeId) -> Result<std::sync::Arc<rizzdb_core::EnumDef>> {
    rc.enum_def(id).ok_or_else(|| Error::InvalidValue {
        message: format!("unknown enum type id {}", id.get()),
    })
}

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    match name {
        "ENUM_FIRST" => Some(eval_first_or_last(args, rc, true)),
        "ENUM_LAST" => Some(eval_first_or_last(args, rc, false)),
        "ENUM_RANGE_ALL" => Some(eval_range_all(args, rc)),
        "ENUM_RANGE" => Some(eval_range_bounds(args, rc)),
        _ => None,
    }
}

fn eval_first_or_last(args: &[Value], rc: &dyn Resources, first: bool) -> Result<Value> {
    if args.len() != 2 {
        return Err(invalid(if first {
            "enum_first requires 1 argument"
        } else {
            "enum_last requires 1 argument"
        }));
    }
    let id = resolve_enum_id(&args[0])?;
    let def = lookup_enum(rc, id)?;
    let lbl = if first {
        def.labels.first()
    } else {
        def.labels.last()
    };
    match lbl {
        Some(l) => Ok(Value::Enum(EnumVal::new(id, l.sort_order))),
        None => Err(Error::query_error(
            rizzdb_core::QueryErrorKind::ObjectNotInPrerequisiteState,
            format!("enum {} contains no values", def.local_name()),
        )),
    }
}

fn eval_range_all(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 2 {
        return Err(invalid("enum_range requires 1 or 2 arguments"));
    }
    let id = resolve_enum_id(&args[0])?;
    let def = lookup_enum(rc, id)?;
    let elem = ArrayElemType::Enum(id);
    if def.labels.is_empty() {
        return Ok(Value::Array(ArrayVal::empty(elem)));
    }
    let vals: Vec<Value> = def
        .labels
        .iter()
        .map(|l| Value::Enum(EnumVal::new(id, l.sort_order)))
        .collect();
    Ok(Value::Array(ArrayVal::from_values(
        elem,
        &[vals.len()],
        &[1],
        &vals,
    )?))
}

fn eval_range_bounds(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if args.len() != 3 {
        return Err(invalid("enum_range requires 1 or 2 arguments"));
    }
    let id = resolve_enum_id(&args[0])?;
    let def = lookup_enum(rc, id)?;
    let extract_ord = |v: &Value| -> Result<Option<i64>> {
        match v {
            Value::Null => Ok(None),
            Value::Enum(ev) if ev.type_id == id => Ok(Some(ev.sort_order)),
            Value::Text(s) => match def.parse_value(s)? {
                Value::Enum(ev) => Ok(Some(ev.sort_order)),
                _ => unreachable!(),
            },
            _ => Err(Error::query_error(
                rizzdb_core::QueryErrorKind::DatatypeMismatch,
                "enum_range bounds must have the same enum type".to_owned(),
            )),
        }
    };
    let lo_ord = extract_ord(&args[1])?;
    let hi_ord = extract_ord(&args[2])?;
    let elem = ArrayElemType::Enum(id);
    let vals: Vec<Value> = def
        .labels
        .iter()
        .filter(|l| {
            lo_ord.is_none_or(|lo| l.sort_order >= lo) && hi_ord.is_none_or(|hi| l.sort_order <= hi)
        })
        .map(|l| Value::Enum(EnumVal::new(id, l.sort_order)))
        .collect();
    if vals.is_empty() {
        return Ok(Value::Array(ArrayVal::empty(elem)));
    }
    Ok(Value::Array(ArrayVal::from_values(
        elem,
        &[vals.len()],
        &[1],
        &vals,
    )?))
}
