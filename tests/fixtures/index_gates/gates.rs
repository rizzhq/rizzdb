// Fixture of `cargo xtask check-disallowed` (Phase 29c, review of item 7, F3): in
// `crates/rizzdb-index/src`, an item whose doc starts with `**Test support**` or `**Test only**`
// is gated on `feature = "testing"`, on itself or on an enclosing block. The script expects
// exactly the lines that end with a VIOLATION comment to be reported. Never compiled.

/// **Test support**: gated on the item.
#[cfg(feature = "testing")]
pub fn gated_item() {}

/// **Test support**: gated with another condition beside the feature.
#[cfg(all(feature = "testing", not(loom)))]
#[cfg_attr(not(test), allow(dead_code))]
pub fn gated_with_loom() {}

/// **Test support**: no gate at all.
pub fn ungated() {} // VIOLATION: the marker without a gate

/// **Test only:** the colon form of the marker, no gate.
pub const UNGATED_CONST: u32 = 1; // VIOLATION: the colon form is a marker too

/// **Test support**: excluded by the feature, not gated on it.
#[cfg(not(feature = "testing"))]
pub fn negated() {} // VIOLATION: `not(feature = "testing")` is not a gate

/// **Test support**: an allowance, not a gate.
#[cfg_attr(feature = "testing", allow(dead_code))]
pub fn cfg_attr_only() {} // VIOLATION: `cfg_attr` is not a gate

/// A doc whose first line is not a marker; a later line says **Test support**: not checked.
pub fn later_marker_line() {}

/// **Test support**: the block is gated.
#[cfg(feature = "testing")]
impl Writer {
    /// **Test support**: inside a gated block.
    pub fn in_gated_block(&self) -> &str {
        "a { brace in a string does not open a block"
    }
}

impl Writer {
    /// A production method; its braces close before the next one.
    pub fn production(&self) {
        if true {}
    }

    /// **Test support**: inside an ungated block.
    pub fn in_ungated_block(&self) {} // VIOLATION: the block is not gated
}

#[cfg(feature = "testing")]
mod gated_module {
    /// **Test support**: inside a gated inline module.
    pub fn in_gated_module() {}

    impl Writer {
        /// **Test support**: two blocks deep, the outer one gated.
        pub fn two_deep(&self) {}
    }
}

/// A plain struct.
pub struct Plain {
    /// **Test only:** a field of an ungated struct.
    pub hook: u32, // VIOLATION: a field is an item too
}
