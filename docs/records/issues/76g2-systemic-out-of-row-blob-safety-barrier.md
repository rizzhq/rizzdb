---
id: IS-76g2
title: "Systemic out-of-row blob safety barrier, PreAggJoin Decimal exactness, ordered bounds, and blob/optimizer oracles"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-76g2 — Systemic out-of-row blob safety barrier, PreAggJoin Decimal exactness, ordered bounds, and blob/optimizer oracles

## Goal

Eliminate Round 5 blind BARS findings in `txn-core` (1 P0, 1 P1) and `exec-core` (1 P0) systemically via runtime/type barriers and adversarial CI oracles:

1. **Out-of-row blob safety barrier (`txn-core` P0 + whole failure class):** Add a `debug_assert!` guard in `Row::slot` (`crates/rizzdb-core/src/schema.rs`) rejecting reads of unresolved out-of-row blob slots, fix `Txn::create_index_def` (`crates/rizzdb-txn/src/txn/ddl.rs`) to resolve blobs across all unique/ordered index columns before `TxnIndexes::record_with_undo`, and add an `inline_blob_threshold = 8` B adversarial test suite covering DDL, `UNIQUE`, savepoints, ordered/bitmap/JSON/FTS indexes, and SQL.
2. **Ordered filter-limit scan `ReadBudget` (`txn-core` P1):** Meter `accepted` / `out` across iterations of `index_range_filter_limit_columns_bounded` and `index_range_filter_limit` (`crates/rizzdb-txn/src/ordered.rs`) so large `LIMIT`/tie-group/empty-projection scans cannot bypass `QueryMemoryPool`.
3. **`PreAggJoin` Decimal exactness & standard overflow error class (`exec-core` P0):** Widen Stage-1 narrow `Decimal(p <= 18, s)` `SUM`/`AVG` to `Decimal(38, s)` (via a single-authority `rizzdb-core` helper per `ADR-0026`), narrow back to `Decimal(18, s)` / compute `AVG` in Stage 2 after filtering unmatched `fact` rows and combining opposite-sign groups, gate out wide `Decimal(p > 18, s)` and fallible `STRING_AGG`/`ARRAY_AGG` from `PreAggJoin`, ensure plain `SUM(Decimal)` overflow surfaces `Error::NumericOverflow` (not `Error::InvalidQuery`), and add a `PreAggJoin` ON vs OFF differential perturbation oracle.

## References

- `refs/postgres/src/backend/access/common/detoast.c`: detoast boundary enforcement before index key extraction.
- `refs/postgres/src/backend/executor/nodeAgg.c`: widened transition state separation from final aggregate output precision.

## Outcome

- **Out-of-row blob safety barrier (`Row::slot` + `ddl.rs` + `reference.rs`):**
  - Added `debug_assert!(self.blob_at(c.index()).is_none(), ...)` to `Row::slot` (`crates/rizzdb-core/src/schema.rs`).
  - Fixed `Txn::create_index_def` (`crates/rizzdb-txn/src/txn/ddl.rs`) to resolve out-of-row blobs across the union of all existing unique ordered indexes plus the newly staged index before rebuilding `TxnIndexes` tuples.
  - The new `Row::slot` barrier + `inline_value_threshold = 8` oracle immediately surfaced and fixed three additional bugs in `crates/rizzdb-store/src/reference.rs`: (1) `RefAuthority::index_added` reading `.blb` files inside the commit section (`ADR-0003`) — fixed by adding `ApplySink::backfill_index` invoked outside the commit section in `crates/rizzdb-txn/src/build.rs`; (2) debug `check_index_deltas` reading `.blb` inside the commit section; and (3) `RefAuthority::{index_owner, index_entries, index_keys_chunk}` calling `RefIndex::prefix_of` on unresolved out-of-row blobs — fixed via `RefIndex::prefix_of_resolved`.
- **Ordered and PK filter-limit scan `ReadBudget` + cancellation:**
  - Added `ReadBudget` charging and cooperative `check_cancel()` polling across `index_range_filter_limit`, `filter_limit_accept_chunk`, `index_range_filter_limit_columns_bounded` (`crates/rizzdb-txn/src/ordered.rs`), and `scan_range_filter_limit_columns` (`crates/rizzdb-txn/src/txn/read.rs`).
- **`PreAggJoin` Decimal exactness & standard overflow error class:**
  - Added single-authority `DataType::{pre_agg_widened_sum_type, is_wide_decimal, finish_sum_value, widened_sum_units}` in `crates/rizzdb-core/src/types.rs` (`ADR-0026`).
  - Generalized `AggState::Sum`, `Aggregate::plan_from_parts_with_widened`, `Aggregator` (`SparseGroups::One/Two/Many` and dense), `Stage2Agg::SumWidened`, and `PreAggJoin::narrow_sums` so both integers and narrow `Decimal(p <= 18, s)` widen to `Decimal(38, s)` in Stage 1 and narrow/finalize with `Error::NumericOverflow` (never `InvalidQuery`) after dimension matching.
  - Gated out wide `Decimal(p > 18, s)` `SUM`/`AVG` and fallible `STRING_AGG`/`ARRAY_AGG` from `PreAggJoin::plan`.
- **Permanent systemic oracles & verification:**
  - Added `pre_agg_join_on_vs_off_differential_oracle` and `low_inline_blob_threshold_adversarial_oracle` (`crates/rizzdb-query/tests/fast/sql/pre_agg_join_and_blob_oracle.rs`) and `filter_limit_scans_enforce_read_budget_and_cancellation` (`crates/rizzdb-txn/tests/fast/read_bounds.rs`).
  - Verified with `scripts/check-closeout.py --pre-push` (21/21 passed, including 3,897 pg-compat and 433 ORM tests).

