# 0010. Data types for P0

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-0
- **Related:** ADR 0009

## Context

The end-to-end experiment needs `id`, `category`, `value` and a JSON `payload`. The type
system determines comparison, hashing and NULL semantics in the model, the representations
and the operators, so it must be consistent everywhere from Phase 0 on.

## Decision

- Types: `Int64`, `Float64`, `Bool`, `Text` (UTF-8), `Json`. All columns are nullable unless
  declared `NOT NULL`.
- `Json` is stored as validated, normalized text (parsed with `serde_json` on write and
  serialized compactly). It is opaque to the planner in P0. Only equality on the normalized
  text and extraction functions in projections are supported.
- `Float64` comparison uses a total order (`f64::total_cmp`). NaN equals NaN for grouping
  and hashing, consistent with PostgreSQL ordering behavior.
- Predicates use SQL three-valued logic (comparisons with NULL yield NULL, and filters keep
  only TRUE). Grouping treats NULLs as one group.
- No implicit casts in P0. Mismatched types are an error at query build time.

## Alternatives considered

- **Binary JSON (JSONB-like):** faster path access, but nothing in P0 uses JSON paths.
- **Decimal, timestamp and date types:** not needed for the experiment. Added with the SQL
  frontend.

## Consequences

- The reference model must implement the same NULL and float semantics, so these rules are
  tested in Phase 0.
- Adding types later is additive to `Value` and `ColumnVec`.
