# 0021. Columnar query results

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.7; P0 review decision 1)
- **Related:** amends ADR 0009

## Context

`ResultSet` is `Vec<Vec<Value>>`. At 1 % selectivity, building it costs about 400 µs for
~10 000 rows on every path, half of the index lookup time (P0 review, V3).

## Decision

- `ResultSet` becomes column metadata plus a sequence of `Batch`es (ADR 0009, with `Dict`
  text). Rows are assembled only at an API boundary that needs them (a row iterator on the
  result; later the wire protocol).
- The reference evaluator produces the same batches; result equality is logical (ADR 0009
  `Column` equality).
- V3 is re-run with the Phase 7 method and threshold after the change.

## Alternatives considered

- **Keep row results:** every large result pays the conversion.
- **Arrow record batches now:** ADR 0009's reasons stand; the conversion stays mechanical.

## Consequences

- Public API change for query results; tests compare batches or the row view.
