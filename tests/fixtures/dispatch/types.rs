// Fixture of `scripts/check-disallowed.sh` (Phase 22 exit 4, ADR 0026 decision 3): names of
// the `Decimal`, `Date` and `Timestamp` variants outside the type-dispatch point. The script
// expects exactly the lines that end with a VIOLATION comment to be reported. This file is
// never compiled.

use nexdb_core::Value::*; // VIOLATION: a glob import of Value
use nexdb_core::types::DataType::*; // VIOLATION: a glob import of DataType
use nexdb_core::TypeKind::{Date, Int64}; // VIOLATION: a braced import of a variant
use nexdb_core::DataType::{
    Bool,
    Timestamp, // VIOLATION: a braced import over several lines
};
use nexdb_core::{DataType, Decimal, TimestampMicros, Value}; // the types, not variants
use nexdb_core::DataType as T; // VIOLATION: an alias hides the enum's variants (T::Date)
use nexdb_core::{TypeKind as K, Value}; // VIOLATION: a braced alias

fn storage(v: &Value, t: DataType) -> i64 {
    let a = matches!(v, Value::Decimal(_)); // VIOLATION: a Value variant
    let b = t == DataType::Date; // VIOLATION: a DataType variant
    let c = t.kind() == nexdb_core::TypeKind::Timestamp; // VIOLATION: a TypeKind variant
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
        Value::Date(nexdb_core::Date::MIN)
    }
}

#[cfg(test)]
fn a_test_helper() -> Value {
    Value::Timestamp(nexdb_core::TimestampMicros::MIN)
}

#[cfg(all(test, loom))]
mod loom_tests {
    fn exempt_too() -> bool {
        matches!(DataType::Date, DataType::Date)
    }
}

// Code after a test module is checked again (the exemption ends at its closing brace).
fn after_the_test_module(t: DataType) -> bool {
    t == DataType::Timestamp // VIOLATION: code after a test module
}
