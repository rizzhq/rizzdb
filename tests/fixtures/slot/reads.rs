// Fixture of `cargo xtask check-disallowed` (Phase 16, "Reading paths"; fixture since Phase
// 28): positional slot reads (`values` indexed by position) in engine code. The script expects
// exactly the lines that end with a VIOLATION comment to be reported. This file is never
// compiled.

fn engine(row: &Row, c: ColumnId) -> Value {
    let a = row.values()[c.index()].clone(); // VIOLATION: no marker
    let b = &row.values()[0]; // slot: a marker on the same line allows it
    // slot: the marker on the line before allows the read
    let d = row.values()[1].clone();
    let e = row.values()[2].clone(); // VIOLATION: the marker allowed only the line after it
    // slot: a marker on a read's own line does not carry to the next line
    let f = row.values()[3].clone(); // slot: own marker
    let g = row.values()[4].clone(); // VIOLATION: the marker above was on a read
    let h = row.slot(c); // `Row::slot`: not a positional read
    let i = row
        .values()[5] // VIOLATION: a chain split by rustfmt
        .clone();
    a
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(row: &Row) -> Value {
        row.values()[0].clone()
    }
}

fn after_the_test_module(row: &Row) -> Value {
    row.values()[0].clone() // VIOLATION: the test module ends at its closing brace
}
