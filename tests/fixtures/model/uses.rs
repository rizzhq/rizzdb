// Fixture of `cargo xtask check-disallowed` (Phase 29b, M4 step Q3): `rizzdb_model` is not named
// under `crates/*/src` outside `rizzdb-bench`, test code included. The script expects exactly
// the lines that end with a VIOLATION comment to be reported. This file is never compiled.

use rizzdb_model::history::Op; // VIOLATION: an import
use rizzdb_model; // VIOLATION: the crate alone

fn f() {
    let _ = rizzdb_model::seed::env_seed(); // VIOLATION: a path
    let _ = <rizzdb_model::Model>::new; // VIOLATION: a qualified path
    // A comment naming rizzdb_model is not code.
    /// A doc comment naming rizzdb_model is not code.
    let _ = my_rizzdb_model::x(); // a longer name: not a use
    let _ = rizzdb_models::x(); // a longer name: not a use
    let _ = "rizzdb_model::seed"; // a string literal: not a use
    let _ = rizzdb_seed::env_seed(); // the seed crate
}

#[cfg(test)]
mod tests {
    use rizzdb_model::Model; // VIOLATION: test code is not exempt

    #[test]
    fn t() {
        let _ = ("a // b", rizzdb_model::seed::proptest_config()); // VIOLATION: after a string with slashes
    }
}
