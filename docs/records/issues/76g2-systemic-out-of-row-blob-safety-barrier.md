---
id: IS-76g2
title: "Systemic out-of-row blob safety barrier, PreAggJoin Decimal exactness, ordered bounds, and blob/optimizer oracles"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
