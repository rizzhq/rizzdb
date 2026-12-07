//! Cost-based access-path selection (Phase 31, amending ADR-0032).
//!
//! Replaces the fixed selectivity fractions (`BITMAP_MAX_FRACTION_ROW`,
//! `BITMAP_MAX_FRACTION_COLUMN`) with an explicit per-row / per-column cost model comparing a
//! bitmap-driven fetch against its full-scan alternative (`TableColumnsScan` on row-primary LSM
//! and column-primary tables, `RowScan` on reference tables).
//!
//! Calibrated against selectivity sweeps across narrow (4-col), medium (6-col `facet-sel`), and
//! wide (16-col, 2/8/12 projected) tables:
//! - **Row-primary (projected scan):** `TableColumnsScan` decodes only the needed columns of each
//!   row, while random bitmap fetch pays per-candidate LSM lookup overhead plus per-column slot
//!   decode. Crosses over near ~21–24 % for 2-column lookups and `FacetPath::Fetch`, rising to
//!   ~32–36 % when 8–12 columns are projected.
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

/// Cost model weights (relative cost units, calibrated against release sweeps on row-primary
/// and column-primary LSM tables).
const ROW_SCAN_PER_ROW: f64 = 0.15;
const ROW_SCAN_PER_COL: f64 = 0.05;
const ROW_FETCH_PER_ROW: f64 = 1.60;
const ROW_FETCH_PER_COL: f64 = 0.08;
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
            let scan = ROW_SCAN_PER_ROW + ROW_SCAN_PER_COL * scan_cols + filter_cost;
            let facet = if input.is_facet_fetch {
                ROW_FACET_FETCH_OVERHEAD
            } else {
                0.0
            };
            let fetch = ROW_FETCH_PER_ROW + ROW_FETCH_PER_COL * fetch_cols + residual_cost + facet;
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

/// Per-entry ordered-index walk weights (relative to the `ROW_SCAN_*` and `COL_SCAN_*` scales
/// above; calibrated against 200k-row release sweeps of `OrderedIndex` vs `TableColumnsScan`):
/// - Column-primary: `COUNT(*)` via single-cursor `index_range_count` (~110 ns/entry vs ~6.0 ns/row
///   columnar scan -> crossover ~5.5 %); row-fetching ordered reads (~300 ns/entry index walk +
///   `RowId` sort + dense-group lookup -> crossover ~2.5 % at 1 col, ~5 % at 6 cols).
/// - Row-primary: `COUNT(*)` (~110 ns/entry vs ~69 ns/row projected row scan -> crossover ~61 %);
///   row-fetching ordered reads (~680 ns/entry -> crossover ~11 % at 1 col).
const COL_ORDERED_COUNT_PER_ENTRY: f64 = 7.70;
const COL_ORDERED_ENTRY_PER_ROW: f64 = 21.0;
const ROW_ORDERED_COUNT_PER_ENTRY: f64 = 0.52;
const ROW_ORDERED_ENTRY_PER_ROW: f64 = 3.20;

/// Inputs to the unbounded ordered-index-vs-scan cost model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderedCostInput {
    /// Physical storage of the table (`Row` or `Column`).
    pub storage: TableStorage,
    /// Estimated total rows in the table.
    pub rows: u64,
    /// Estimated ordered-index entries visited in the range.
    pub candidates: u64,
    /// Number of columns the alternative full scan must read.
    pub scan_cols: usize,
    /// Number of columns the ordered-index path must fetch from storage (`0` for count-only).
    pub fetch_cols: usize,
    /// Number of filter conjuncts evaluated by the full scan.
    pub filter_conjuncts: usize,
    /// Number of residual filter conjuncts still evaluated after the ordered read.
    pub residual_conjuncts: usize,
    /// `true` when the query is answered directly by single-cursor `index_range_count` without
    /// fetching rows or materializing `RowId`s.
    pub count_only: bool,
}

/// Estimates the relative cost of an unbounded ordered-index scan vs. its full-scan alternative.
#[allow(clippy::cast_precision_loss)]
pub fn estimate_ordered_vs_scan(input: OrderedCostInput) -> ScanCost {
    let rows = input.rows as f64;
    let candidates = input.candidates as f64;
    let scan_cols = input.scan_cols.max(1) as f64;
    let fetch_cols = input.fetch_cols as f64;
    let filter_cost = FILTER_EVAL_PER_CONJUNCT * input.filter_conjuncts as f64;
    let residual_cost = FILTER_EVAL_PER_CONJUNCT * input.residual_conjuncts as f64;

    let (scan_per_row, ordered_per_row) = match input.storage {
        TableStorage::Reference | TableStorage::Lsm => {
            let scan = ROW_SCAN_PER_ROW + ROW_SCAN_PER_COL * scan_cols + filter_cost;
            let ordered = if input.count_only {
                ROW_ORDERED_COUNT_PER_ENTRY
            } else {
                ROW_ORDERED_ENTRY_PER_ROW + ROW_FETCH_PER_COL * fetch_cols + residual_cost
            };
            (scan, ordered)
        }
        TableStorage::Column => {
            let scan = COL_SCAN_PER_ROW + COL_SCAN_PER_COL * scan_cols + filter_cost;
            let ordered = if input.count_only {
                COL_ORDERED_COUNT_PER_ENTRY
            } else {
                COL_ORDERED_ENTRY_PER_ROW + COL_FETCH_PER_COL * fetch_cols + residual_cost
            };
            (scan, ordered)
        }
    };

    ScanCost {
        bitmap: candidates * ordered_per_row,
        scan: rows * scan_per_row,
    }
}

/// Returns `true` when the cost model prefers the unbounded ordered-index path over the full scan.
pub fn choose_ordered_vs_scan(input: OrderedCostInput) -> bool {
    estimate_ordered_vs_scan(input).prefer_bitmap()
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
        // 2-column lookup (scan_cols = 2, fetch_cols = 2, 1 conjunct): crossover near ~21 %.
        let narrow = BitmapCostInput {
            storage: TableStorage::Lsm,
            rows: 1_000,
            candidates: 205,
            scan_cols: 2,
            fetch_cols: 2,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            is_facet_fetch: false,
        };
        assert!(choose_bitmap_vs_scan(narrow));
        assert!(!choose_bitmap_vs_scan(BitmapCostInput {
            candidates: 220,
            ..narrow
        }));

        // Wide 12-column projection (scan_cols = 13, fetch_cols = 12, 1 conjunct): crossover near ~36 %.
        let wide = BitmapCostInput {
            storage: TableStorage::Lsm,
            rows: 1_000,
            candidates: 350,
            scan_cols: 13,
            fetch_cols: 12,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            is_facet_fetch: false,
        };
        assert!(choose_bitmap_vs_scan(wide));
        assert!(!choose_bitmap_vs_scan(BitmapCostInput {
            candidates: 370,
            ..wide
        }));

        // Facet Fetch with residual (3 cols, 2 conjuncts): crossover near ~24 %.
        let facet = BitmapCostInput {
            storage: TableStorage::Lsm,
            rows: 1_000,
            candidates: 235,
            scan_cols: 3,
            fetch_cols: 3,
            filter_conjuncts: 2,
            residual_conjuncts: 2,
            is_facet_fetch: true,
        };
        assert!(choose_bitmap_vs_scan(facet));
        assert!(!choose_bitmap_vs_scan(BitmapCostInput {
            candidates: 250,
            ..facet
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

    #[test]
    fn ordered_index_crossover_matches_measured_sweep() {
        // Column-primary COUNT(*) via index_range_count: crossover near ~5.5%.
        let col_count = OrderedCostInput {
            storage: TableStorage::Column,
            rows: 1_000_000,
            candidates: 50_000, // 5%
            scan_cols: 1,
            fetch_cols: 0,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            count_only: true,
        };
        assert!(choose_ordered_vs_scan(col_count));
        assert!(!choose_ordered_vs_scan(OrderedCostInput {
            candidates: 175_000, // 17.5% -> TableColumnsScan wins
            ..col_count
        }));

        // Column-primary 1-column row-fetching aggregate: crossover near ~2.7%.
        let col_sum = OrderedCostInput {
            storage: TableStorage::Column,
            rows: 1_000_000,
            candidates: 20_000, // 2%
            scan_cols: 2,
            fetch_cols: 1,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            count_only: false,
        };
        assert!(choose_ordered_vs_scan(col_sum));
        assert!(!choose_ordered_vs_scan(OrderedCostInput {
            candidates: 50_000, // 5% -> TableColumnsScan wins
            ..col_sum
        }));

        // Row-primary COUNT(*): crossover near ~61%.
        let row_count = OrderedCostInput {
            storage: TableStorage::Lsm,
            rows: 1_000_000,
            candidates: 500_000, // 50%
            scan_cols: 1,
            fetch_cols: 0,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            count_only: true,
        };
        assert!(choose_ordered_vs_scan(row_count));
        assert!(!choose_ordered_vs_scan(OrderedCostInput {
            candidates: 700_000, // 70% -> TableColumnsScan wins
            ..row_count
        }));

        // Row-primary 1-column row-fetching aggregate: crossover near ~11%.
        let row_sum = OrderedCostInput {
            storage: TableStorage::Lsm,
            rows: 1_000_000,
            candidates: 100_000, // 10%
            scan_cols: 2,
            fetch_cols: 1,
            filter_conjuncts: 1,
            residual_conjuncts: 0,
            count_only: false,
        };
        assert!(choose_ordered_vs_scan(row_sum));
        assert!(!choose_ordered_vs_scan(OrderedCostInput {
            candidates: 175_000, // 17.5% -> TableColumnsScan wins
            ..row_sum
        }));
    }
}
