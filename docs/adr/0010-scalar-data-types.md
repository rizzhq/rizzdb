# ADR-0010 — Scalar data types

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0009](0009-own-batch-type-arrow-later.md)

## Context

The end-to-end experiment needs `id`, `category`, `value` and a JSON `payload`. The type
system determines comparison, hashing, NULL and aggregate semantics in the model, the
representations and the operators. It must be consistent everywhere onward, and
results must be identical across access paths.

## Decision

### Types

- `Int64`, `Float64`, `Bool`, `Text` (UTF-8), `Json`. All columns are nullable unless
  declared `NOT NULL`.
- `Json` is stored as validated, normalized text (parsed with `serde_json` on write and
  serialized compactly). It is initially opaque to the planner: only equality on the normalized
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
- Integer `value` columns use `Int64`, so their aggregates are compared exact bit-for-bit.

### Casts

- No implicit casts initially. Mismatched types are an error at query build time.

## Alternatives considered

- **Binary JSON (JSONB-like):** faster path access, deferred until JSON path expressions and indexing are added.
- **Decimal, timestamp and date types:** not needed for the experiment. Added with the SQL
  frontend.
- **Deterministic float summation (sort by `RowId` first):** exact cross-path equality, but
  adds a sort to every float aggregate, which is too expensive for general scans.

## Consequences

- The reference model must implement the same NULL, float and overflow semantics, so these
  rules are tested.
- Adding types later is additive to `Value` and `ColumnVec`.

## Amendments

### 2026-11-26

Changes from the initial decision:

- `Decimal { precision, scale }`, `Date` and `Timestamp` exist, mapped onto the five physical types; they did not wait for the SQL frontend ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)).
- Aggregates: `SUM(Decimal)` returns `Decimal(18, s)` with `NumericOverflow`, `AVG(Decimal)` returns `Float64`, SUM and AVG of dates and timestamps are rejected ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) decision 5).
- Primary keys may be composite ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)).
- Still holds: float canonicalization and total order, JSON normalized, `i128` sums, no implicit casts.

### 2026-12-11

SQL expressions, comparisons, `CASE`/`COALESCE`, `SUM`, and `INSERT`/`UPDATE` literals now support
implicit numeric promotion along `Int64 -> Decimal -> Float64`, with exact `i64` vs `f64` and
128-bit `i64` vs `Decimal` comparisons and pushdown-preserving lossless literal coercion in the
binder (`float_col > 0`, `dec_col > 10`, `int_col = 1.0`). Non-numeric implicit casts (e.g.
`INT = TEXT`, `INT LIKE '..'`) remain strictly rejected.

### 2026-12-07 — [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md)

Adds typed SQL JSON path extractors (`->`, `->>`, `JSON_*`), `Encoding::JsonShredded`, and JSON path indexing over `DataType::Json`.

### 2026-12-11 — [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md)

Aligns SQL scalar types, IEEE-754 float semantics, `i128`-accumulated `SUM`, and `SQLSTATE` error codes with PostgreSQL Layer 1 compatibility.

### 2026-12-22 — [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)

Replaces 'no implicit casts' with PostgreSQL's 3-tier `CoercionContext::{Implicit, Assignment, Explicit}` lattice and bind-time `unknown` literal resolution.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Replaces `serde_json` DOM parsing in `rizzdb-core` with a pure-Rust streaming JSON normalizer and `TrackedVec`-backed `JsonTape`.
