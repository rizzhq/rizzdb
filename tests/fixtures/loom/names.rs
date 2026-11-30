// Fixture of `cargo xtask check-disallowed` (Phase 28, "Check commands"): the loom command's
// filter `loom_` selects every test whose path contains it, so no `fn` or `mod` name may
// contain `loom_` after an identifier character, and a `fn` or `mod` whose name starts with
// `loom_` must be cfg(loom)-gated (a loom file, or an allowed loom module with a `cfg` naming
// `loom`). The script expects exactly the lines that end with a VIOLATION comment to be
// reported. This file is never compiled; `gated_loom.rs` beside it is the loom-file case.

#[cfg(all(test, loom))]
mod loom_tests {
    fn loom_publish_and_read() {} // a loom test: allowed
    fn helper() {} // allowed: no `loom_`
    mod loom_inner {} // allowed: inside a gated loom module
    fn bloom_inside() {} // VIOLATION: `bloom_` matches the filter, also in a loom module
    fn brace_in_a_string() -> &'static str {
        "}" // a brace in a string does not close the module
    }
}

fn loom_x() {} // VIOLATION: a `loom_` test outside a gated module

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
/// A doc comment between the attributes and the module.
pub(crate) mod loom_flag {} // allowed: an allowed name, gated

#[cfg(all(test, loom))]
mod loom_read_guard; // allowed: an allowed name, gated, from a file

#[cfg(all(test, loom))]
#[path = "pipeline_loom.rs"]
mod loom_tests; // allowed: a loom file, gated

#[cfg(test)]
mod loom_tests_untested {} // VIOLATION: not an allowed name, and not gated by loom
mod loom_helpers {} // VIOLATION: `loom_` module outside cfg(loom)
mod loom_flag {} // VIOLATION: an allowed name without the cfg
#[cfg(all(test, not(loom)))]
mod loom_tests {} // VIOLATION: `not(loom)` is not a loom gate
#[cfg(test)]
#[path = "close_loom.rs"]
mod close_model; // VIOLATION: a loom file declared without the cfg
mod pipeline_loom; // VIOLATION: a loom file declared without the cfg
#[cfg(loom)]
fn loom_top_level() {} // VIOLATION: a gated `fn`, but not in a loom module or file

fn bloom_filter_rejects() {} // VIOLATION: `bloom_` matches the filter
pub(crate) fn no_loom_here() {} // VIOLATION: `_loom_` matches the filter
pub mod publish_loom_tests {} // VIOLATION: a module name
    async fn indented_bloom_check() {} // VIOLATION: indented, any qualifier
fn bloom() {} // allowed: no `loom_`
fn loom() {} // allowed: no `loom_`
// fn bloom_in_a_comment() {} is not code
// fn loom_in_a_comment() {} is not code
