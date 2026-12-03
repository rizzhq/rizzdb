//! Cost-based access-path selection (Phase 31, amending ADR-0032).
//!
//! Replaces the fixed selectivity fractions (`BITMAP_MAX_FRACTION_ROW`,
//! `BITMAP_MAX_FRACTION_COLUMN`) with an explicit per-row / per-column cost model comparing a
//! bitmap-driven fetch against its full-scan alternative (`RowScan` on a row-primary table,
//! `TableColumnsScan` on a column-primary table).
//!
//! Calibrated against the Phase 24–25 GCE sweeps (`p24-pre`, `p25-post` A10c; P2 decision log
//! rows 33(c) and 59):
//! - **Row-primary:** sequential row scan vs. random row fetch crosses over near ~70 % for
//!   single-conjunct lookups.
//! - **Column-primary query lookup:** batched dense-group column fetch (`LsmAuthority::multi_get`
//!   with `Projection::Columns`) skips evaluating answered filter conjuncts (and skips reading
//!   unprojected filter columns), beating `TableColumnsScan` through 50 % (closing P2's 50 %
//!   column-lookup miss, decision log row 59) and crossing over near ~57–74 % depending on how
//!   many columns are fetched.
//! - **Column-primary facet `Fetch`:** fetches all filter, selection and counted columns and
//!   evaluates the full residual filter, disjunctive selections and multi-column counts over the
//!   union of candidate bitmaps, beating `TableColumnsScan` through 25 % and losing at 50 %
//!   (crossover near ~35 %).

use rizzdb_core::TableStorage;

/// Cost model weights (arbitrary relative cost units, normalized to 1.0 = one row scanned
/// sequentially from the row store).
const ROW_SCAN_PER_ROW: f64 = 1.00;
const ROW_FETCH_PER_ROW: f64 = 1.60;
const ROW_FACET_FETCH_OVERHEAD: f64 = 0.15;

const COL_SCAN_PER_ROW: f64 = 0.15;
const COL_SCAN_PER_COL: f64 = 0.15;
const COL_FETCH_PER_ROW: f64 = 0.55;
const COL_FETCH_PER_COL: f64 = 0.22;
const COL_FACET_FETCH_OVERHEAD: f64 = 0.90;

const FILTER_EVAL_PER_CONJUNCT: f64 = 0.12;

/// Inputs to the bitmap-vs-scan cost model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitmapCostInput {
    /// Physical storage of the table (`Row` or `Column`).
    pub storage: TableStorage,
    /// Estimated total rows in the table (from captured bitmap roots).
    pub rows: u64,
    /// Estimated candidate rows returned by the bitmap scan / facet union.
    pub candidates: u64,
    /// Number of columns the alternative full scan must read.
    pub scan_cols: usize,
    /// Number of columns the bitmap fetch must read.
    pub fetch_cols: usize,
    /// Number of filter conjuncts evaluated by the full scan.
    pub filter_conjuncts: usize,
    /// Number of residual filter conjuncts still evaluated after the bitmap fetch.
    pub residual_conjuncts: usize,
    /// `true` for [`crate::FacetPath::Fetch`] (disjunctive selections + multi-column counts),
    /// `false` for a query [`crate::Scan::Bitmap`].
    pub is_facet_fetch: bool,
}

/// Estimated costs of the two competing access paths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScanCost {
    /// Estimated cost of the bitmap-driven fetch path.
    pub bitmap: f64,
    /// Estimated cost of the alternative full scan (`RowScan` or `TableColumnsScan`).
    pub scan: f64,
}

impl ScanCost {
    /// Returns `true` when the bitmap path is estimated to be at least as cheap as the scan.
    pub fn prefer_bitmap(self) -> bool {
        self.bitmap <= self.scan
    }
}

/// Estimates the relative cost of a bitmap fetch vs. its full-scan alternative.
#[allow(clippy::cast_precision_loss)]
pub fn estimate_bitmap_vs_scan(input: BitmapCostInput) -> ScanCost {
    let rows = input.rows as f64;
    let candidates = input.candidates as f64;
    let scan_cols = input.scan_cols.max(1) as f64;
    let fetch_cols = input.fetch_cols as f64;
    let filter_cost = FILTER_EVAL_PER_CONJUNCT * input.filter_conjuncts as f64;
    let residual_cost = FILTER_EVAL_PER_CONJUNCT * input.residual_conjuncts as f64;

    let (scan_per_row, fetch_per_row) = match input.storage {
        TableStorage::Reference | TableStorage::Lsm => {
            let scan = ROW_SCAN_PER_ROW + filter_cost;
            let facet = if input.is_facet_fetch {
                ROW_FACET_FETCH_OVERHEAD
            } else {
                0.0
            };
            let fetch = ROW_FETCH_PER_ROW + residual_cost + facet;
            (scan, fetch)
        }
        TableStorage::Column => {
            let scan = COL_SCAN_PER_ROW + COL_SCAN_PER_COL * scan_cols + filter_cost;
            let facet = if input.is_facet_fetch {
                COL_FACET_FETCH_OVERHEAD
            } else {
                0.0
            };
            let fetch = COL_FETCH_PER_ROW + COL_FETCH_PER_COL * fetch_cols + residual_cost + facet;
            (scan, fetch)
        }
    };

    ScanCost {
        bitmap: candidates * fetch_per_row,
        scan: rows * scan_per_row,
    }
}

/// Returns `true` when the cost model prefers the bitmap path over the full scan.
pub fn choose_bitmap_vs_scan(input: BitmapCostInput) -> bool {
    estimate_bitmap_vs_scan(input).prefer_bitmap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_primary_50_percent_lookup_prefers_bitmap_while_facet_fetch_prefers_scan() {
        // P2 decision log row 59: 50% selectivity query lookup on column-primary chooses Bitmap.
        let query_50 = BitmapCostInput {
            storage: TableStorage::Column,
            rows: 1_000,
            candidates: 500,
            scan_cols: 2,
            fetch_cols: 2,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            is_facet_fetch: false,
        };
        assert!(
            choose_bitmap_vs_scan(query_50),
            "50% column lookup must choose bitmap: {:?}",
            estimate_bitmap_vs_scan(query_50)
        );

        // At 65% selectivity on the same 2-col lookup, TableColumnsScan wins.
        let query_65 = BitmapCostInput {
            candidates: 650,
            ..query_50
        };
        assert!(
            !choose_bitmap_vs_scan(query_65),
            "65% column lookup should choose scan: {:?}",
            estimate_bitmap_vs_scan(query_65)
        );

        // Facet Fetch at 25% chooses Fetch; at 50% chooses Scan (P2 row 33(c)).
        let facet_25 = BitmapCostInput {
            storage: TableStorage::Column,
            rows: 1_000,
            candidates: 250,
            scan_cols: 3,
            fetch_cols: 3,
            filter_conjuncts: 2,
            residual_conjuncts: 2,
            is_facet_fetch: true,
        };
        assert!(
            choose_bitmap_vs_scan(facet_25),
            "25% column facet fetch must choose Fetch: {:?}",
            estimate_bitmap_vs_scan(facet_25)
        );
        let facet_50 = BitmapCostInput {
            candidates: 500,
            ..facet_25
        };
        assert!(
            !choose_bitmap_vs_scan(facet_50),
            "50% column facet fetch must choose Scan: {:?}",
            estimate_bitmap_vs_scan(facet_50)
        );
    }

    #[test]
    fn row_primary_crossover_matches_measured_sweep() {
        let base = BitmapCostInput {
            storage: TableStorage::Lsm,
            rows: 1_000,
            candidates: 695,
            scan_cols: 2,
            fetch_cols: 2,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            is_facet_fetch: false,
        };
        assert!(choose_bitmap_vs_scan(base));
        assert!(!choose_bitmap_vs_scan(BitmapCostInput {
            candidates: 710,
            ..base
        }));
    }

    #[test]
    fn pruning_filter_column_improves_bitmap_cost_on_column_primary() {
        let with_filter_col = BitmapCostInput {
            storage: TableStorage::Column,
            rows: 1_000,
            candidates: 600,
            scan_cols: 2,
            fetch_cols: 2,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            is_facet_fetch: false,
        };
        let pruned_filter_col = BitmapCostInput {
            fetch_cols: 1,
            ..with_filter_col
        };
        assert!(
            estimate_bitmap_vs_scan(pruned_filter_col).bitmap
                < estimate_bitmap_vs_scan(with_filter_col).bitmap
        );
    }
}
