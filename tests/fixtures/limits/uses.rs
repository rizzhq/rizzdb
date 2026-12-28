// Fixture of `cargo xtask check-disallowed` (query limits): outside
// `crates/rizzdb-sql/src/limits.rs`, production code compares a statement's shape against a
// limit only through `Limit::check` (ADR-0066), never by naming a `MAX_*` limit constant.
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

fn bad_uses(items: &[u8]) -> Result<()> {
    if items.len() >= MAX_COLUMNS { // VIOLATION: ad-hoc column check
        return Err(err());
    }
    let cap = rizzdb_sql::limits::MAX_JOINS + 1; // VIOLATION: limit constant by path
    let n = crate::limits::
        MAX_AST_NODES; // VIOLATION: path split over lines
    let _w = MAX_WINDOWS; // VIOLATION: ad-hoc window limit check
    // Comments naming MAX_COLUMNS and literals like "MAX_CTES" are ignored.
    let _ = "MAX_CTES";
    Limit::Columns.check(items.len(), || "SELECT list".into())?;
    let _cap = Limit::Joins.max() + 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt() {
        let _ = MAX_TOKENS + MAX_EXPR_DEPTH;
    }
}
