---
id: ISS-v17h
title: "Add xtask audit lint for unchunked multi-row scan/fetch loops missing budget or cancel checks"
status: done
priority: P2
milestone: MS-0032
depends: [ISS-4gts]
created: 2026-12-14
adrs: [ADR-0067]
closed: 2026-12-14
---

# ISS-v17h — Add xtask audit lint for unchunked multi-row scan/fetch loops missing budget or cancel checks

## Goal

Multiple blind Red-Team rounds across `MS-0028` and `MS-0029` surfaced unchunked multi-row
`multi_get`, `fetch_rows_columns`, `index_read`, and PK scan loops that bypassed `QueryMemoryPool`
or omitted `check_query_cancel()`. Extend `tools/xtask` (`check-disallowed` or a dedicated
fixture-tested audit lint) to flag multi-row storage fetch/scan calls in `rizzdb-query` and
`rizzdb-txn` that lack an explicit chunk/budget/cancel annotation or approved allowlist entry.

Once `ISS-4gts` lands the streaming `Txn` cursors, this lint becomes a deny rule rather than an
annotation audit: `rizzdb-query` (and other crates outside `rizzdb-txn`) may not call the
monolithic multi-row read APIs (`scan_range*`, `index_range*`, `index_read`, `multi_get`,
`fetch_rows_columns`) except through an allowlist entry with a reason, with fixture tests for
both the deny and the allowlist paths.

## Behavior

- `cargo xtask check-disallowed` adds the whole-range reads rule (ADR-0067, `whole_reads` in
  `tools/xtask/src/lint.rs`). In production code of `rizzdb-query`, `rizzdb-server` and `rizzdb`,
  every method call of a read that returns a whole range or id list at once is reported:
  `scan_range`, `scan_range_columns`, `scan_range_keep_columns`, `index_range_keep_columns`,
  `index_read`, `multi_get` and `fetch_rows_columns`.
- A call passes only with a `// whole-read: <why it is bounded>` marker, on its line or the
  line before. That marker is the allowlist entry with its reason, the same convention as
  `// slot:`. Test code is exempt; ranges are otherwise read through `scan_range_stream` /
  `index_ranges_stream`.
- The 36 existing calls carry reasons:
  - chunks of at most 4,096 (or 256) ids with a cancellation check per chunk (facets, FTS/JSON
    pushdown);
  - one top-N page;
  - the facet candidate sets, reserved in the pool from the range's count first;
  - the facet sort's candidate fetch;
  - the `Reader` trait defaults that `Txn` overrides;
  - the `VirtualReader` / `CatalogReader` forwarding and virtual tables already in memory.

## Tests

- Fixture `tests/fixtures/reads/whole.rs`: three violations (a PK range, a call split over
  lines, an id list). It also passes marked calls (line before, same line), a cursor call,
  comments and string literals, a method definition, and test code.
- `tools/xtask` unit test `every_rule_reports_exactly_its_fixture_lines` (now 15 cases).

## Outcome

Done. Whole-range reads above `rizzdb-txn` must give their bound at the call site
(ADR-0067 amendment); the lint covers `rizzdb-query`, `rizzdb-server` and `rizzdb` (51 files,
36 marked calls). No call was rewritten: each one is already chunked, a single page, reserved
first, or a wrapper. The cursors cover the unbounded ranges since ISS-4gts. `rizzdb-bench` is
not scanned (measurement harness).

