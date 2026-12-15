// Fixture of `cargo xtask check-disallowed` (AST module): outside `rizzdb-sql` and the old
// engine, nothing names the parser's syntax tree; statements are parsed and bound with
// `rizzdb_sql::{parse, bind}` (ADR-0079).
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

use rizzdb_sql::ast::Statement; // VIOLATION: imports the tree
use rizzdb_sql::{ast::SqlExpr, bind}; // VIOLATION: in a group
use rizzdb_sql::{BoundStatement, Parsed, parse};

fn bad(sql: &str) -> bool {
    matches!(rizzdb_sql::ast::parse_sql(sql), Ok(_)) // VIOLATION: a full path
}

fn good(sql: &str) -> bool {
    let ast = rizzdb_sql::parse(sql).is_ok();
    ast
}

#[cfg(test)]
mod tests {
    fn tests_count_too() {
        let _ = rizzdb_sql :: ast :: parse_sql("SELECT 1"); // VIOLATION: test code too
    }
}
