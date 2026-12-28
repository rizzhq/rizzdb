// Fixture of `cargo xtask check-disallowed` (budgeted blob reads): query and index read modules
// in `rizzdb-txn` must resolve out-of-row `.blb` values through pre-I/O budgeted helpers
// (`resolve_*_budgeted` or `Txn::resolve_row` / `Txn::resolve_slot` / `Txn::resolve_row_slots`)
// instead of calling raw `read_blob` or unbudgeted `blobs::resolve_*` (ADR-0089).
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

fn bad_blob_reads(row: &Row, def: &TableDef, reader: &dyn BlobReader) -> Result<()> {
    let _ = crate::blobs::resolve_slot_cow(row, def, c, reader)?; // VIOLATION: unbudgeted slot
    let _ = crate::blobs::resolve_row_slots(row, cols, reader)?; // VIOLATION: unbudgeted row slots
    let _ = crate::blobs::resolve_row_owned(row.clone(), reader)?; // VIOLATION: unbudgeted row
    let _ = reader.read_blob(kind, bref)?; // VIOLATION: raw VFS blob read
    let _ = row.clone().resolve_all(reader)?; // VIOLATION: unbudgeted resolve_all
    let _ = resolve_slot_cow(row, def, c, reader)?; // VIOLATION: unqualified unbudgeted call
    // Budgeted helpers and Txn methods are allowed.
    let _ = crate::blobs::resolve_slot_cow_budgeted(row, def, c, reader, budget)?;
    let _ = crate::blobs::resolve_row_slots_budgeted(row, cols, reader, budget)?;
    let _ = crate::blobs::resolve_row_owned_budgeted(row.clone(), reader, budget)?;
    let _ = self.resolve_slot(row, def, c)?;
    let _ = self.resolve_row_slots(row, cols)?;
    let _ = self.resolve_row(row.clone())?;
    let _ = self.resolve_row_budgeted(row.clone(), budget)?;
    // blob-budget: caller supplies BudgetedBlobReader
    let _ = reader.read_blob(kind, bref)?;
    Ok(())
}

#[cfg(feature = "testing")]
fn testing_helper_is_exempt(reader: &dyn BlobReader) -> Result<()> {
    let _ = reader.read_blob(kind, bref)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt() {
        let _ = crate::blobs::resolve_slot_cow(row, def, c, reader);
        let _ = reader.read_blob(kind, bref);
    }
}
