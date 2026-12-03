---
id: ADR-0021
title: "Columnar query results"
status: accepted
created: 2026-11-02
---

# ADR-0021 — Columnar query results

- **Status:** Accepted (2026-11-03, with the [Phase 12 spec](../archive/phases/phase-12-columnar-results.md); agent judgment, P1 delegated by the user 2026-11-02)
- **Audit (2026-11-26):** checked against the code and later ADRs: the Decision matches the code.
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.7; P0 review decision 1)
- **Related:** amends ADR-0009

## Context

`ResultSet` is `Vec<Vec<Value>>`. At 1 % selectivity, building it costs about 400 µs for
~10 000 rows on every path, half of the index lookup time (P0 review, V3).

## Decision

- `ResultSet` becomes column metadata plus a `Vec` of **result batches**: typed columns (ADR
  0009 `Column`, with `Dict` text) **without `row_ids`**, since projections and aggregates have
  no row identity. This amends ADR-0009's "every batch carries `row_ids`" for results only;
  scan batches keep them. A stream instead of a `Vec` comes with the wire protocol.
- Rows are assembled only at an API boundary that needs them (a row iterator on the result).
- The reference evaluator produces results of the same type (batches of `Column`s), with its
  own batch boundaries and plain `Text` columns (Phase 12: chunks of at most 3 rows). Result
  equality is logical: same rows in the same order, regardless of batch boundaries and of
  text's physical form (ADR-0009 `Column` equality).
- V3 is re-run with the Phase 7 method and threshold after the change.

## Alternatives considered

- **Keep row results:** every large result pays the conversion.
- **Arrow record batches now:** ADR-0009's reasons stand; the conversion stays mechanical.

## Consequences

- Public API change for query results; tests compare batches or the row view.
