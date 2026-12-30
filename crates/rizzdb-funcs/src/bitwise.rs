//! PostgreSQL integer bitwise operators (`&`, `|`, `#`, `~`, `<<`, `>>`).

use rizzdb_core::{Error, Result, Value};

use super::{invalid, value_data_type};

#[derive(Clone, Copy)]
enum IntWidth {
    I16,
    I32,
    I64,
}

impl IntWidth {
    fn from_value(v: &Value) -> Option<(Self, i64)> {
        match v {
            Value::Int16(n) => Some((Self::I16, i64::from(*n))),
            Value::Int32(n) => Some((Self::I32, i64::from(*n))),
            Value::Int64(n) => Some((Self::I64, *n)),
            _ => None,
        }
    }

    fn wider(self, other: Self) -> Self {
        match (self, other) {
            (Self::I64, _) | (_, Self::I64) => Self::I64,
            (Self::I32, _) | (_, Self::I32) => Self::I32,
            (Self::I16, Self::I16) => Self::I16,
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn wrap(self, x: i64) -> Value {
        match self {
            Self::I16 => Value::Int16(x as i16),
            Self::I32 => Value::Int32(x as i32),
            Self::I64 => Value::Int64(x),
        }
    }
}

fn require_int(v: &Value, op: &str) -> Result<(IntWidth, i64)> {
    IntWidth::from_value(v).ok_or_else(|| {
        Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("operator {op} does not exist for {:?}", value_data_type(v)),
        )
    })
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn eval_shift(width: IntWidth, lhs: i64, shift: i64, left: bool) -> Result<Value> {
    let s = i32::try_from(shift).map_err(|_| Error::NumericOverflow)?;
    let u = s as u32;
    let out = match (width, left) {
        (IntWidth::I16, true) => {
            let v = (lhs as i16 as i32).wrapping_shl(u);
            Value::Int16(v as i16)
        }
        (IntWidth::I16, false) => {
            let v = (lhs as i16 as i32).wrapping_shr(u);
            Value::Int16(v as i16)
        }
        (IntWidth::I32, true) => Value::Int32((lhs as i32).wrapping_shl(u)),
        (IntWidth::I32, false) => Value::Int32((lhs as i32).wrapping_shr(u)),
        (IntWidth::I64, true) => Value::Int64(lhs.wrapping_shl(u)),
        (IntWidth::I64, false) => Value::Int64(lhs.wrapping_shr(u)),
    };
    Ok(out)
}

pub(super) fn try_eval(name: &str, args: &[Value]) -> Option<Result<Value>> {
    match name {
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => Some((|| {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            if matches!(args[0], Value::Null) || matches!(args[1], Value::Null) {
                return Ok(Value::Null);
            }
            let (wl, a) = require_int(&args[0], name)?;
            let (wr, b) = require_int(&args[1], name)?;
            let w = wl.wider(wr);
            let res = match name {
                "BIT_AND" => a & b,
                "BIT_OR" => a | b,
                _ => a ^ b,
            };
            Ok(w.wrap(res))
        })()),
        "BIT_NOT" => Some((|| {
            if args.len() != 1 {
                return Err(invalid("BIT_NOT requires exactly 1 argument"));
            }
            if matches!(args[0], Value::Null) {
                return Ok(Value::Null);
            }
            let (w, a) = require_int(&args[0], "~")?;
            Ok(w.wrap(!a))
        })()),
        "BIT_SHL" | "BIT_SHR" => Some((|| {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            if matches!(args[0], Value::Null) || matches!(args[1], Value::Null) {
                return Ok(Value::Null);
            }
            let (wl, a) = require_int(&args[0], name)?;
            let (_, b) = require_int(&args[1], name)?;
            eval_shift(wl, a, b, name == "BIT_SHL")
        })()),
        _ => None,
    }
}
