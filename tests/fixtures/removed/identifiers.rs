// Fixture of `cargo xtask check-disallowed` (Phase 25b exit 10): identifiers of retired column
// projections. The script expects exactly the lines that end with a VIOLATION comment to be
// reported. This file is never compiled.

use rizzdb_core::ProjectionDef; // VIOLATION: a type
use rizzdb_core::{ProjectionId, TableId}; // VIOLATION: a braced import

fn engine(e: &Engine, t: TableId) -> usize {
    e.create_projection("p", t, vec![]); // VIOLATION: a call
    e.drop_projection(p); // VIOLATION: a call
    let stats = e.projection_stats(); // VIOLATION: an accessor
    e.wait_for_coverage(ts); // VIOLATION: an accessor
    match change {
        CatalogChange::CreateProjection { .. } => 1, // VIOLATION: a variant
        CatalogChange::DropProjection(_) => 2, // VIOLATION: a variant
        _ => 0,
    }
    let a = AccessPath::Column; // VIOLATION: a variant
    let s = Scan::Column(c); // VIOLATION: a variant
    let k = FileKind::Segment; // VIOLATION: a variant
    let r = RepKey::Projection(id); // VIOLATION: a variant
    let b = GenerationBuild::new(); // VIOLATION: a type
    let w: SwapKind = todo!(); // VIOLATION: a type
    let g = SegmentBuilder::default(); // VIOLATION: a type
    // A comment naming SwapKind counts as well. // VIOLATION: comments are not exempt
    let ok1 = AccessPath::TableColumns; // another variant: not a use
    let ok2 = RowScan::Columns; // a longer name: not a use
    let ok3 = e.create_projection_like(); // a longer name: not a use
    let ok4 = MyProjectionDefs::new(); // a longer name: not a use
    // legacy: the marker on the line before allows the name in a refusal message
    let m = "CatalogChange::CreateProjection";
    let n = "FileKind::Segment"; // legacy: a marker on the same line allows it
    let o = "SwapKind"; // VIOLATION: the marker covers one line only
    0
}

#[cfg(test)]
mod tests {
    fn test_code_is_not_exempt(e: &Engine) {
        e.wait_for_coverage(ts); // VIOLATION: test code
    }
}
