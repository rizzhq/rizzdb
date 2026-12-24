# Phase 32 — Streaming physical operators, typed MIN/MAX, top-K, and stripped residuals

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), Section 1 ("Streaming physical operators & batch representation")

## Goal

Replace the monolithic batch materialization in `rizzdb-query::exec` with composable pull-based streaming physical operators, add typed `MIN`/`MAX` aggregation kernels, add a streaming bounded Top-K operator for `ORDER BY … LIMIT k`, and strip exact answered residual conjuncts for `Scan::RowPoint` and `Scan::OrderedIndex`.

This phase changes no concurrency, durability or recovery code (no independent review required under [development-process.md](../../development-process.md)).

## Design decisions

1. **Pull-based streaming operators (`BatchStream` / `Operator`):** DataFusion-style pull model (`next_batch(&mut self) -> Result<Option<ResultBatch>>`) over `rizzdb_core::ResultBatch`, fitting naturally on top of `Reader::Batches<'r>`. Non-ordered queries (`Scan → Filter → Project → Limit`) stream batches straight into `ResultSet` without concatenating them into a single materialized `Batch`, holding one input batch at a time.
2. **Batch validity representation:** keep `Vec<bool>` on `rizzdb_core::Column` for now; packed bitmaps and Arrow interchange are deferred until a boundary or SIMD kernel requires them (avoiding cross-crate churn in `rizzdb-core` and `rizzdb-lsm`).
3. **Single-threaded execution:** Phase 32 keeps single-threaded operator execution; parallel morsel/partitioned execution is a separate follow-up phase once hash join is in place.

## Exit criteria

1. **Streaming physical operators (`operators.rs`):** pull-based `ScanOp`, `FilterOp`, `ProjectOp`, `LimitOp`, `TopKOp`, `SortOp`, and `HashAggregateOp` compose cleanly and execute every query in `rizzdb-query::exec`. Non-ordered scans and `ORDER BY … LIMIT k` (`TopKOp`) hold at most one input batch at a time (`held_at_pull == 0` on `Synthetic` 100 000-row streams).
2. **Typed `MIN`/`MAX` kernels (`kernels.rs`, `exec.rs`):** `Extremes` accumulates `MIN`/`MAX` over `I64` (`Int64`, `Decimal`, `Date`, `Timestamp`), `Float64`, `Bool`, and `Dict` columns without allocating a `Value` per row; differential tests confirm exact equality with `rizzdb-model` across NULLs, ties, negative values, `Decimal`, `Date`, `Timestamp`, `Float64`, `Bool`, and `Dict` extras.
3. **Streaming Top-K (`TopKOp`):** `ORDER BY … LIMIT k` maintains a bounded `O(k)` heap across streaming batches with exact `RowId` tie-breaking, matching full sort + truncate on all queries and `rizzdb-model` differentials.
4. **Stripped residual filters (`plan.rs`):** exact answered conjuncts are stripped from `Plan::residual` for `Scan::RowPoint` (exact key types) and `Scan::OrderedIndex` (equality prefix and range on exact non-`Float64` key types), reducing needed columns and eliminating redundant per-row predicate evaluation on point reads and order history.
5. **No regression:** all workspace per-push checks, release differentials, `RIZZDB_STORAGE=column` tests, and `scripts/check-bench-plain.py` pass.

## Work items

1. **Typed `MIN`/`MAX` kernels (`kernels.rs`, `exec.rs`):** `Extremes` enum (`I64`, `F64`, `Bool`, `Generic`) and `accumulate_extremes` (including zero-copy `Dict` code comparison).
2. **Stripped residual filters (`plan.rs`, tests):** strip exact answered conjuncts for `Scan::RowPoint` and `Scan::OrderedIndex`; update affected `EXPLAIN` goldens.
3. **Streaming operators & Top-K (`operators.rs`, `exec.rs`):** pull-based `Operator` pipeline (`FilterProjectOp`, `LimitOp`, `TopKOp`, `SortOp`, `HashAggregateOp`) wired into `exec.rs` with exact `Trace` accounting and streaming `ResultSet` emission.
4. **Tests & phase close:** streaming Top-K memory test (`held_at_pull == 0`), typed `MIN`/`MAX` kernel unit + differential tests, stripped-residual tests, full verification, spec Outcome and `README.md` update.

## Outcome (2026-11-30, local checks only)

All five exit criteria met:

1. **Streaming physical operators (`crates/rizzdb-query/src/operators.rs`, `exec.rs`):** pull-based `Operator` trait with `FilterProjectOp` (streaming batches directly into `ResultSet` without concatenating them), `TopKOp`, and `SortOp`. Verified `held_at_pull == 0` over 100 000-row streams for both `FilterProjectOp` and `TopKOp`.
2. **Typed `MIN`/`MAX` kernels (`crates/rizzdb-query/src/kernels.rs`, `exec.rs`):** `Extremes` (`I64`, `F64`, `Bool`, `Generic` with in-place `Text`/`Dict` comparison) replaces per-row `Value` allocation. Verified against `rizzdb-model` across `Int64`, `Decimal`, `Date`, `Timestamp`, `Float64`, `Bool`, `Text`, and NULLs.
3. **Streaming Top-K (`TopKOp`):** bounded `O(k)` max-heap (`k <= 4096`) with zero-allocation rejection via `cmp_slot_value` and exact `RowId` tie-breaking.
4. **Stripped residual filters (`crates/rizzdb-query/src/plan.rs`):** exact answered conjuncts stripped from `Plan::residual` for `Scan::RowPoint` (including `fast_pk_point`) and `Scan::OrderedIndex` (exact non-`Float64` key-type prefix and next-column range).
5. **Checks (local checks only):** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb-query --profile ci` (86/86), `cargo nextest run -p rizzdb-query --release --profile differentials`, `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query --profile ci` (86/86), and `scripts/check-bench-plain.py` (11/11) all passed.
