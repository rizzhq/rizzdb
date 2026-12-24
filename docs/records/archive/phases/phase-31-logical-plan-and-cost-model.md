# Phase 31 — Logical plan, rewrites and cost-based access-path selection

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), Section 1 ("Logical plan & rewrite layer")
- **ADR amendments:** [ADR-0032](../../adr/0032-filtered-facet-counts-and-bitmap-selection.md) (fixed selectivity fractions replaced by the cost model)

## Goal

Introduce a typed logical plan IR (`LogicalPlan`) and a rule-based rewrite layer in `rizzdb-query`, move access-path selection to a cost-based physical planning step that closes P2's 50 % column-lookup miss (decision log rows 33(c), 59), and remove avoidable planner fixed cost on light queries (primary-key point lookups and ordered-index history queries).

This phase changes no concurrency, durability or recovery code (no independent review required under [development-process.md](../../development-process.md)).

## Exit criteria

1. **Logical IR & typing:** `LogicalPlan` represents `TableScan`, `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`, `Join` (`Inner`, `Left`, `Semi`, `Anti`) and `Empty`, exposes typed output schemas (`LogicalPlan::schema`), formats cleanly (`Display` / `explain_logical`), and lowers every `BoundQuery`.
2. **Rule-based rewrites:** `optimize(LogicalPlan)` performs 3-valued constant folding and boolean simplification, top-level filter contradiction elimination (preserving un-grouped aggregates over 0 rows), filter merging, predicate pushdown (including across joins), projection pruning, and limit folding. Differential tests against `rizzdb-model` confirm identical results across randomized expressions, NULLs, `Float64`, `Decimal`, aggregates and `LIMIT 0`.
3. **Cost-based access-path selection:** a cost model (`cost.rs`) replaces the fixed selectivity thresholds (`BITMAP_MAX_FRACTION_ROW`, `BITMAP_MAX_FRACTION_COLUMN`) for both query `Scan::Bitmap` and facet `FacetPath::Fetch`. On a column-primary table at 50 % selectivity, a query bitmap lookup chooses `Scan::Bitmap` (closing P2 decision log row 59) while a facet `Fetch` with a residual filter chooses `FacetPath::Scan`. ADR-0032 is amended in the same commit.
4. **Light-query planner cost:** primary-key point lookups skip `Reader::indexes_of` and bitmap root captures, `needed_columns` is computed without cloning `BoundQuery`, and `BoundExpr` conjunct extraction avoids recursive per-node `Vec` allocations. Verified by a counting `Reader` test.
5. **No regression:** all workspace per-push and phase-close checks pass.

## Public interfaces

- `rizzdb_query::LogicalPlan`, `rizzdb_query::JoinKind`, `rizzdb_query::Schema`
- `rizzdb_query::logical_plan(reader, query) -> Result<LogicalPlan>`
- `rizzdb_query::optimize(plan: LogicalPlan) -> LogicalPlan`
- `rizzdb_query::explain_logical(reader, query) -> Result<String>`
- `rizzdb_query::plan_logical(reader, logical: &LogicalPlan) -> Result<Plan>`
- `rizzdb_query::Scan::Empty` (for constant-folded empty plans / `LIMIT 0`; skips storage reads)
- `rizzdb_query::cost::{ScanCost, BitmapCostInput, choose_bitmap_vs_scan}`
- `BITMAP_MAX_FRACTION_ROW` and `BITMAP_MAX_FRACTION_COLUMN` are removed (superseded by the cost model).

## Work items

1. **Logical IR (`logical.rs`)**: `LogicalPlan`, `JoinKind`, `Schema`, `Display`, `LogicalPlan::from_bound`, `logical_plan`, `explain_logical`, and unit tests.
2. **Rewrite pass (`rewrite.rs`)**: `simplify_expr`, contradiction detection, filter merge, predicate pushdown (scan + join), projection pruning, limit folding, `optimize`, and unit + differential tests.
3. **Cost model & physical planning (`cost.rs`, `plan.rs`, `facets.rs`, `exec.rs`)**: `Scan::Empty`, `cost.rs`, `plan_logical`, wire `plan()` through `logical_plan` → `optimize` → `plan_logical`, update `facets.rs` to use `cost.rs`, amend ADR-0032, update planner tests.
4. **Light-query fast path (`plan.rs`, `ast.rs`)**: lazy `indexes_of`, allocation-free `conjuncts` traversal, clone-free `needed_columns_with_filter`, fast path for simple PK point lookups; verified by unit tests.
5. **Phase close**: run full checks, update `README.md`, record outcome below.

## Outcome (2026-11-30, local checks only)

All five exit criteria met:

1. **Logical IR & typing (`crates/rizzdb-query/src/logical.rs`):** `LogicalPlan` (`TableScan`, `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`, `Join`, `Empty`), `JoinKind`, `Schema`, `Display`, `LogicalPlan::from_bound`, `LogicalPlan::join`, `logical_plan`, and `explain_logical`.
2. **Rule-based rewrites (`crates/rizzdb-query/src/rewrite.rs`):** `optimize` and `simplify_expr` (3-valued constant folding, De Morgan's, negated comparisons, comparison normalization, top-level filter contradiction detection preserving un-grouped aggregates over 0 rows, filter merging, predicate pushdown into scans and across joins, projection pruning, limit folding). Verified against `rizzdb-model` across 4 seeds × 200 randomized 3VL queries (`randomized_three_valued_rewrites_match_model`).
3. **Cost-based access-path selection (`crates/rizzdb-query/src/cost.rs`, `plan.rs`, `facets.rs`):** `choose_bitmap_vs_scan` replaces `BITMAP_MAX_FRACTION_ROW` and `BITMAP_MAX_FRACTION_COLUMN`; 50 % column-primary query lookups now choose `Scan::Bitmap` (closing P2 decision log row 59) while 50 % column-primary facet `Fetch` chooses `FacetPath::Scan`. `Scan::Empty` skips storage for constant-folded empty plans and `LIMIT 0`. ADR-0032 amended in the same commit.
4. **Light-query planner cost (`plan.rs`, `ast.rs`):** single-conjunct PK point lookups take a fast path bypassing `LogicalPlan` construction, rewrites and `Reader::indexes_of`; multi-conjunct PK lookups and column-primary PK ranges defer `indexes_of`; `BoundQuery::needed_columns_with_filter` eliminates `BoundQuery::clone()`; `BoundExpr::for_each_conjunct` avoids recursive `Vec` allocations. Verified via `CountingReader` tests.
5. **Checks (local checks only):** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb-query -p rizzdb-bench -p rizzdb-model --profile ci` (195/195), `cargo nextest run -p rizzdb-query --release --profile differentials`, `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query --profile ci` (83/83), and `scripts/check-bench-plain.py` (11/11) all passed.
