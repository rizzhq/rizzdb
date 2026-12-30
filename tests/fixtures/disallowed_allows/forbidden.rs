// Fixture for `forbidden_prod_lint_attrs`: zero-allowlist production safety/size lint suppressions.

#[allow(clippy::result_large_err)] // VIOLATION: large error suppression in prod
fn bad_large_err_allow() {}

#[expect(clippy::unwrap_used, reason = "bypass")] // VIOLATION: unwrap_used suppression in prod
fn bad_unwrap_expect() {}

#[cfg_attr(all(), allow(clippy::todo))] // VIOLATION: non-test cfg_attr todo suppression
fn bad_cfg_todo() {}

#[allow(clippy::unimplemented)] // VIOLATION: unimplemented suppression
fn bad_unimplemented() {}

#[allow(clippy::dbg_macro)] // VIOLATION: dbg_macro suppression
fn bad_dbg() {}

#[allow(clippy::undocumented_unsafe_blocks)] // VIOLATION: undocumented unsafe suppression
fn bad_unsafe_doc() {}

#[allow(clippy::too_many_arguments)]
fn ok_unrelated_allow() {}

#[cfg_attr(test, allow(clippy::unwrap_used))]
fn ok_test_cfg_attr() {}

#[cfg(test)]
mod tests {
    #[allow(clippy::unwrap_used)]
    fn ok_in_test_mod() {}
}

#[cfg(loom)]
mod loom_only {
    #[allow(clippy::unwrap_used)]
    fn ok_in_loom_mod() {}
}
