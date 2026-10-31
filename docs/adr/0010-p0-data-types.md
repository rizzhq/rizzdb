# 0010. Data types for P0

- **Status:** Accepted (2026-10-31, with the Phase 0 spec)
- **Date:** 2026-10-31
- **Phase / spec:** phase-0
- **Related:** ADR 0009

## Context

The end-to-end experiment needs `id`, `category`, `value` and a JSON `payload`. The type
system determines comparison, hashing, NULL and aggregate semantics in the model, the
representations and the operators. It must be consistent everywhere from Phase 0 on, and
results must be identical across access paths.

## Decision

### Types

- `Int64`, `Float64`, `Bool`, `Text` (UTF-8), `Json`. All columns are nullable unless
  declared `NOT NULL`.
- `Json` is stored as validated, normalized text (parsed with `serde_json` on write and
  serialized compactly). It is opaque to the planner in P0. Only equality on the normalized
  text and extraction functions in projections are supported.

### Floats

- On write, `-0.0` is canonicalized to `+0.0` and every NaN to one canonical positive NaN.
- After canonicalization, ordering and equality (`=`, grouping, hashing) use `f64::total_cmp`.
  This gives `NaN = NaN` and NaN sorting after `+Infinity`, which matches PostgreSQL's
  ordering behavior.

### NULLs

- Predicates use SQL three-valued logic: comparisons with NULL yield NULL, and filters keep
  only TRUE.
- Grouping treats NULLs as one group.

### Aggregates

- `SUM(Int64)` accumulates in `i128` and fails with `NumericOverflow` if the result does not
  fit in `i64`. `AVG(Int64)` returns `Float64` computed from the exact `i128` sum.
- `SUM`/`AVG(Float64)` are not order-independent. Differential tests compare a float sum `a`
  with the expected `b` as `|a - b| <= 1e-9 * Σ|x| + 1e-12`, where `Σ|x|` is the sum of
  absolute input values (computed by the model). This stays valid under cancellation.
  Everything else is compared exactly.
- The Phase 7 experiment column `value` is `Int64`, so its aggregates are compared exactly.

### Casts

- No implicit casts in P0. Mismatched types are an error at query build time.

## Alternatives considered

- **Binary JSON (JSONB-like):** faster path access, but nothing in P0 uses JSON paths.
- **Decimal, timestamp and date types:** not needed for the experiment. Added with the SQL
  frontend.
- **Deterministic float summation (sort by `RowId` first):** exact cross-path equality, but
  adds a sort to every float aggregate. Not worth it for P0.

## Consequences

- The reference model must implement the same NULL, float and overflow semantics, so these
  rules are tested in Phase 0.
- Adding types later is additive to `Value` and `ColumnVec`.
