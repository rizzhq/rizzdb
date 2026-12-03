// Fixture of `cargo xtask check-disallowed` (Phase 22 exit 4, ADR-0026 decision 3): names of
// the `Decimal`, `Date` and `Timestamp` variants outside the type-dispatch point. The script
// expects exactly the lines that end with a VIOLATION comment to be reported. This file is
// never compiled.

use rizzdb_core::Value::*; // VIOLATION: a glob import of Value
use rizzdb_core::types::DataType::*; // VIOLATION: a glob import of DataType
use rizzdb_core::TypeKind::{Date, Int64}; // VIOLATION: a braced import of a variant
use rizzdb_core::DataType::{
    Bool,
    Timestamp, // VIOLATION: a braced import over several lines
};
use rizzdb_core::{DataType, Decimal, TimestampMicros, Value}; // the types, not variants
use rizzdb_core::DataType as T; // VIOLATION: an alias hides the enum's variants (T::Date)
use rizzdb_core::{TypeKind as K, Value}; // VIOLATION: a braced alias

fn storage(v: &Value, t: DataType) -> i64 {
    let a = matches!(v, Value::Decimal(_)); // VIOLATION: a Value variant
    let b = t == DataType::Date; // VIOLATION: a DataType variant
    let c = t.kind() == rizzdb_core::TypeKind::Timestamp; // VIOLATION: a TypeKind variant
    let d = DataType::Decimal { precision: 4, scale: 2 }; // VIOLATION: a struct variant
    // Value::Date in a comment is not code
    let e = DataType::decimal(12, 2); // the checked constructor: allowed
    let f = Value::date_days(3); // a constructor: allowed
    let g = TimestampMicros::MAX; // a constant of the value type: allowed
    let h = Value::DateLike; // another name: not a variant of the three
    0
}

impl Value {
    fn units(&self) -> i64 {
        match self {
            Self::Decimal(d) => d.units(), // VIOLATION: Self form inside an impl
            _ => 0,
        }
    }
}

// The codec's tag functions are exempt by name (the script passes their names).
pub fn put_value(w: &mut Writer, v: &Value) {
    match v {
        Value::Date(d) => w.i32(d.days()),
        _ => {}
    }
}

fn after_the_exempt_function(v: &Value) -> bool {
    matches!(v, Value::Timestamp(_)) // VIOLATION: code after an exempt function
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_code_is_exempt() -> Value {
        Value::Date(rizzdb_core::Date::MIN)
    }
}

#[cfg(test)]
fn a_test_helper() -> Value {
    Value::Timestamp(rizzdb_core::TimestampMicros::MIN)
}

#[cfg(all(test, loom))]
mod loom_tests {
    fn exempt_too() -> bool {
        matches!(DataType::Date, DataType::Date)
    }
}

// One-line test items (a field, a match arm) exempt only themselves; a multi-line signature is
// exempt up to its body's closing brace.
struct Shapes {
    #[cfg(test)]
    probe: DataType,
    kind: TypeKind,
}

fn arms(t: DataType) -> bool {
    match t {
        #[cfg(test)]
        DataType::Bool => true,
        DataType::Date => false, // VIOLATION: the arm after a test arm
        #[cfg(test)] DataType::Json => true,
        DataType::Timestamp => false, // VIOLATION: the arm after an inline test arm
        _ => false,
    }
}

fn split_arms(t: DataType) -> bool {
    match t {
        #[cfg(test)]
        DataType::Bool
            => true,
        DataType::Date => false, // VIOLATION: the arm after a test arm split over two lines
        _ => false,
    }
}

#[cfg(test)]
fn a_long_signature(
    t: DataType,
) -> bool {
    t == DataType::Date
}

#[cfg(testing)]
fn not_a_test_cfg() -> bool {
    matches!(DataType::Date, DataType::Int64) // VIOLATION: `testing` is not `test`
}

type Kinds = rizzdb_core::TypeKind; // VIOLATION: a type alias hides the enum's variants

// Code after a test module is checked again (the exemption ends at its closing brace).
fn after_the_test_module(t: DataType) -> bool {
    t == DataType::Timestamp // VIOLATION: code after a test module
}
