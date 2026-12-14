---
id: ISS-v17h
title: "Add xtask audit lint for unchunked multi-row scan/fetch loops missing budget or cancel checks"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
---

# ISS-v17h — Add xtask audit lint for unchunked multi-row scan/fetch loops missing budget or cancel checks

## Goal

Multiple blind Red-Team rounds across `MS-0028` and `MS-0029` surfaced unchunked multi-row
`multi_get`, `fetch_rows_columns`, `index_read`, and PK scan loops that bypassed `QueryMemoryPool`
or omitted `check_query_cancel()`. Extend `tools/xtask` (`check-disallowed` or a dedicated
fixture-tested audit lint) to flag multi-row storage fetch/scan calls in `rizzdb-query` and
`rizzdb-txn` that lack an explicit chunk/budget/cancel annotation or approved allowlist entry.
