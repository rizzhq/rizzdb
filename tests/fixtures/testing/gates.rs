// Fixture of `scripts/check-disallowed.sh` (Phase 29a, criterion 4): under `crates/*/src` a
// `pub` or `pub(crate)` `mod testing` or `struct TestHooks` line has, among the attribute lines
// just above it, a line that is exactly `#[cfg(feature = "testing")]` (leading whitespace
// allowed); a `pub(crate)` one may have a line that is exactly `#[cfg(test)]` instead. The
// script expects exactly the lines that end with a VIOLATION comment to be reported. This file
// is never compiled.

#[cfg(feature = "testing")]
pub mod testing;

#[cfg(feature = "testing")]
#[doc(hidden)]
#[derive(Clone)]
pub struct TestHooks {
    pub work_batch: usize,
}

pub mod testing; // VIOLATION: no cfg at all

#[cfg(test)]
pub mod testing; // VIOLATION: cfg(test) is not the feature

#[cfg(any(test, feature = "testing"))]
pub mod testing; // VIOLATION: the feature only, never cfg(any(test, …))

#[cfg(feature = "testing")]

pub struct TestHooks; // VIOLATION: a blank line ends the attribute lines

#[doc(hidden)]
pub struct TestHooks { // VIOLATION: attributes without the cfg
}

#[cfg(feature = "testing")]
fn helper() {}
pub mod testing { // VIOLATION: the cfg gates the item before
}

    #[cfg(feature = "testing")]
    pub mod testing {} // indented, gated: allowed

#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing; // VIOLATION: a cfg_attr naming the feature is not the gate

#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
#[doc(hidden)]
pub struct TestHooks {} // VIOLATION: neither attribute line is the gate

#[cfg(all(feature = "testing", not(loom)))]
pub mod testing; // VIOLATION: not exactly the gate

#[cfg(not(feature = "testing"))]
pub mod testing; // VIOLATION: the opposite of the gate

#[cfg(feature = "testing")] #[doc(hidden)]
pub mod testing; // VIOLATION: the gate shares its line with another attribute

#[cfg(feature = "testing")] // a comment after the gate
pub mod testing; // allowed

#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
#[cfg(feature = "testing")]
pub mod testing; // allowed: the gate is among the attribute lines

pub(crate) mod testing; // VIOLATION: crate-visible, no cfg at all

#[cfg(any(test, feature = "testing"))]
pub(crate) mod testing { // VIOLATION: neither the gate nor exactly cfg(test)
}

#[cfg(test)]
pub struct TestHooks; // VIOLATION: cfg(test) is allowed for a pub(crate) item only

#[cfg(test)]
#[cfg_attr(loom, allow(dead_code))]
pub(crate) mod testing { // a unit-test helper module: allowed
}

    #[cfg(feature = "testing")]
    pub(crate) struct TestHooks; // allowed

pub mod testing_support; // another name: not this rule's
pub struct TestHooksView; // another name: not this rule's
// pub mod testing; a comment is not code
