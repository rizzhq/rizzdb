// Fixture of `cargo xtask check-disallowed` (Phase 29a, criterion 6): `Column::raw_parts_mut`
// is named only in `rizzdb-core/src/batch.rs` and `rizzdb-lsm/src/encoding.rs`. The script
// expects exactly the lines that end with a VIOLATION comment to be reported. This file is
// never compiled.

fn decode(out: &mut Column) {
    let (data, validity) = out.raw_parts_mut(); // VIOLATION: a call
    let parts = Column::raw_parts_mut(out); // VIOLATION: a path call
    let f = Column::raw_parts_mut; // VIOLATION: a function value
    out.raw_parts_mut() // VIOLATION: a call whose chain continues
        .0
        .clear(); // the call is on the first line only
    // A comment naming raw_parts_mut is not code.
    let ok = out.raw_parts_mutable(); // a longer name: not a use
    let ok2 = out.my_raw_parts_mut(); // a longer name: not a use
    out.assert_parts();
}

fn split(out: &mut Column) {
    out
        .raw_parts_mut(); // VIOLATION: a split chain
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(out: &mut Column) {
        let (data, validity) = out.raw_parts_mut();
    }
}

#[cfg(test)]
fn a_test_helper(out: &mut Column) {
    let _ = out.raw_parts_mut();
}

fn after_the_test_items(out: &mut Column) {
    let _ = out.raw_parts_mut(); // VIOLATION: production code after test items
}
