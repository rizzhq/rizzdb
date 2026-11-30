// Fixture of `cargo xtask check-disallowed` (Phase 29a, criterion 4): under `crates/*/src` no
// `cfg(…)`, `cfg!(…)` or `cfg_attr(…)` names both `test` and `feature = "testing"`, except
// `cfg(all(feature = "testing", not(loom)))`. The script expects exactly the lines that end
// with a VIOLATION comment to be reported. This file is never compiled.

#[cfg(any(test, feature = "testing"))] // VIOLATION: any
#[cfg(all(test, feature = "testing"))] // VIOLATION: all
#[cfg(any(feature = "testing", test))] // VIOLATION: the other order
#[cfg(all(not(test), feature="testing"))] // VIOLATION: not(test) names test too
#[cfg_attr(any(test, feature = "testing"), allow(dead_code))] // VIOLATION: cfg_attr
    let on = cfg!(any(test, feature = "testing")); // VIOLATION: the macro, indented
#[cfg(all(any(test, loom), feature = "testing"))] // VIOLATION: nested
#[cfg(test)] #[cfg(any(feature = "testing", test))] // VIOLATION: the second cfg on the line

#[cfg(all(feature = "testing", not(loom)))] // the exception
#[cfg(all(feature = "testing", loom))] // no test: allowed
#[cfg(feature = "testing")]
#[cfg(not(feature = "testing"))]
#[cfg(test)]
#[cfg(all(test, loom))]
#[cfg(test)] #[cfg(feature = "testing")] // two cfgs, each naming one: allowed
#[cfg(any(test, feature = "test-utils"))] // another feature: not this rule's
#[cfg_attr(not(test), allow(dead_code))] // no feature: allowed
// #[cfg(any(test, feature = "testing"))] a comment is not code
