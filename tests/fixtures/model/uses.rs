// Fixture of `scripts/check-disallowed.sh` (Phase 29b, M4 step Q3): `nexdb_model` is not named
// under `crates/*/src` outside `nexdb-bench`, test code included. The script expects exactly
// the lines that end with a VIOLATION comment to be reported. This file is never compiled.

use nexdb_model::history::Op; // VIOLATION: an import
use nexdb_model; // VIOLATION: the crate alone

fn f() {
    let _ = nexdb_model::seed::env_seed(); // VIOLATION: a path
    let _ = <nexdb_model::Model>::new; // VIOLATION: a qualified path
    // A comment naming nexdb_model is not code.
    /// A doc comment naming nexdb_model is not code.
    let _ = my_nexdb_model::x(); // a longer name: not a use
    let _ = nexdb_models::x(); // a longer name: not a use
    let _ = "nexdb_model::seed"; // a string literal: not a use
    let _ = nexdb_seed::env_seed(); // the seed crate
}

#[cfg(test)]
mod tests {
    use nexdb_model::Model; // VIOLATION: test code is not exempt

    #[test]
    fn t() {
        let _ = ("a // b", nexdb_model::seed::proptest_config()); // VIOLATION: after a string with slashes
    }
}
