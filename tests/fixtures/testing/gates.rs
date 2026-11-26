// Fixture of `scripts/check-disallowed.sh` (Phase 29a, criterion 4): under `crates/*/src` a
// `pub mod testing` or `pub struct TestHooks` line follows a `cfg(feature = "testing")` among
// the attribute lines just above it. The script expects exactly the lines that end with a
// VIOLATION comment to be reported. This file is never compiled.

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

pub(crate) mod testing; // not `pub`: not this rule's
pub mod testing_support; // another name: not this rule's
pub struct TestHooksView; // another name: not this rule's
// pub mod testing; a comment is not code
