// Fixture of `scripts/check-disallowed.sh` (Phase 28, "Check commands"): the loom command's
// filter `loom_` selects every test whose path contains it, so no `fn` or `mod` name may
// contain `loom_` after an identifier character. The script expects exactly the lines that end
// with a VIOLATION comment to be reported. This file is never compiled.

#[cfg(all(test, loom))]
mod loom_tests {
    fn loom_publish_and_read() {} // a loom test: allowed
}

mod loom_flag {} // allowed: the name starts with `loom_`

fn bloom_filter_rejects() {} // VIOLATION: `bloom_` matches the filter
pub(crate) fn no_loom_here() {} // VIOLATION: `_loom_` matches the filter
pub mod publish_loom_tests {} // VIOLATION: a module name
    async fn indented_bloom_check() {} // VIOLATION: indented, any qualifier
fn bloom() {} // allowed: no `loom_`
fn loom() {} // allowed: no `loom_`
// fn bloom_in_a_comment() {} is not code
