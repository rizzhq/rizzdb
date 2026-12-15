---
id: MS-0040
title: "Derived indexes as manifest-registered segments"
status: planned
created: 2026-12-15
---

# MS-0040 — Derived indexes as manifest-registered segments

## Goal

Give bitmap, JSON path and full-text indexes one lifecycle ([target architecture](../target-architecture.md) section 5): a bounded
in-memory delta and immutable segments registered in the manifest and completed by WAL replay,
so no index is resident in full, capped in size or rebuilt by a table scan after a crash. Segments
are separate files with signed deltas and their own merge policy (ADR-0083); the old value of an
update comes from the prepared deltas of `MS-0039`.

- Index-versus-scan oracle (`ISS-11ja`).
- Bitmap and facet indexes (`ISS-kjhz`), JSON path index (`ISS-kbja`), full-text index
  (`ISS-wwe3`).
- Deletion of the resident writer and the sidecar lifecycle (`ISS-hxy9`).

## Exit criteria

1. All five issues `done`.
2. The index-versus-scan oracle passes across the crash campaign.
3. Opening a database after an unclean shutdown performs no full index rebuild; recovery time
   is proportional to the WAL since the last checkpoint.
4. No index family has a size cap or a table-scan fallback; resident index memory is bounded
   by the configured delta size.
5. Search relevance parity (`NDCG@10`, `P@10`) unchanged; `fts-probe` and the facet benchmarks
   within 10% of the activation baseline.
6. Zero functional regressions.

## Protocol

Criterion 3: crash a database with 1M and 10M indexed rows after a fixed number of commits and
compare open times. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: `rizzdb-index`, the index lifecycle in `rizzdb-txn`, manifest and checkpoint changes in
`rizzdb-log`. Out: ordered indexes (already LSM trees), new index families.
