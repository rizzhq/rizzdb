// Fixture of `cargo xtask check-disallowed` (canonical value semantics): outside
// `crates/rizzdb-core/src`, production code must use `rizzdb_core::SqlSetKey` instead of
// calling `sql_set_eq`/`sql_set_hash` directly, must not re-introduce retired `PG_CAST_*`
// function-name shims, and must not construct `Value::float(... as f64)` ad hoc.
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

fn bad_uses(a: &Value, b: &Value, n: i64) {
    let _ = a.sql_set_eq(b); // VIOLATION: direct sql_set_eq call
    let _ = Value::sql_set_hash(a, &mut h); // VIOLATION: direct sql_set_hash call
    let _ = "PG_CAST_ARRAY"; // VIOLATION: retired PG_CAST_ARRAY shim
    let _ = "PG_CAST_ARRAY_NUMERIC"; // VIOLATION: retired PG_CAST_ARRAY_NUMERIC shim
    let _ = "PG_CAST_NUMERIC"; // VIOLATION: retired PG_CAST_NUMERIC shim
    let _ = Value::float(n as f64); // VIOLATION: ad-hoc lossy as f64 in Value::float
    let _ = Value::float( // VIOLATION: split Value::float with as f64
        (n + 1) as f64,
    );
    // Comments mentioning sql_set_eq, PG_CAST_ARRAY, or Value::float(n as f64) are ignored.
    let _ok_key = rizzdb_core::SqlSetKey(a.clone());
    let _ok_float = Value::float(1.5);
    let _ok_from = Value::float(f64::from(1i32));
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(a: &Value, b: &Value, n: i64) {
        let _ = a.sql_set_eq(b);
        let _ = "PG_CAST_ARRAY";
        let _ = Value::float(n as f64);
    }
}

fn after_tests(a: &Value, b: &Value) {
    let _ = a.sql_set_eq(b); // VIOLATION: production code after test module
}
