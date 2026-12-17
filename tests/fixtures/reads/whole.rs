// Fixture of `cargo xtask check-disallowed` (whole-range reads): outside `rizzdb-txn`, a key
// or index range is read through the streaming cursors (ADR-0067); a call of a read that
// returns a whole range or id list needs a `// whole-read: <why it is bounded>` marker.
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

fn bad_reads(reader: &dyn Reader, t: TableId, ids: &[RowId]) -> Result<()> {
    let rows = reader.scan_range(t, &range)?; // VIOLATION: whole PK range
    let batch = reader
        .index_range_keep_columns(t, i, &range, &keep, &cols)?; // VIOLATION: split over lines
    let b = txn.fetch_rows_columns(t, ids, &cols)?; // VIOLATION: unbounded id list
    // A comment naming .scan_range_columns( is ignored, and so is "multi_get(".
    let _ = "multi_get(";
    // whole-read: a page of at most `limit` ids.
    let page = reader.fetch_rows_columns(t, &ids[..limit], &cols)?;
    let one = reader.index_read(t, i, &key)?; // whole-read: one unique key
    // whole-read: the chain's first line carries the marker, as rustfmt places it.
    let chained = reader
        .scan_range(t, &range)?
        .into_iter()
        .count();
    let mut out = Vec::new();
    // whole-read: a marker above another statement does not cover the next one.
    out.push(1);
    let next = reader
        .scan_range(t, &range)?; // VIOLATION: marker belongs to the statement above
    let stream = reader.scan_range_stream(t, &range, &keep, &cols)?;
    Ok(())
}

// A method of the same name defined (not called) is not a read.
fn scan_range(&self) {}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt() {
        let _ = txn.multi_get(t, &ids);
    }
}
