---
id: MS-0022
title: "Search and HTAP parity vs. PostgreSQL + extensions"
status: planned
created: 2026-12-11
---

# MS-0022 — Search and HTAP parity vs. PostgreSQL + extensions

## Goal

Close every engine-level search, JSON-filter, and concurrent-write gap exposed by the PostgreSQL +
extensions evaluation ([pg-extensions-eval.md](../experiments/pg-extensions-eval.md)) and the
independent reviews ([2026-12-11-claude.md](../reviews/2026-12-11-claude.md),
[2026-12-12-astra.md](../reviews/2026-12-12-astra.md)), harden the benchmark harness methodology,
and re-verify head-to-head against PostgreSQL 16, ParadeDB (`pg_search`), `pg_duckdb`, and
`pg_mooncake`:

- Harden `scripts/bench/pg_extensions_bench.py` methodology (`ISS-4v9c`): count only confirmed
  commits with post-run inventory/order reconciliation, measure memory at identical container
  boundaries (including backup and compaction), require fingerprints from every participating
  system, and add judged top-10 search relevance checks (frequent, typo, and zero-hit queries);
- True per-document term-frequency BM25 scoring and phrase search in `USING FULLTEXT` (`ISS-c0mf`);
- Preserve FTS Top-K BM25 pushdown with deterministic `ORDER BY bm25() DESC, id ASC` (`ISS-t53m`,
  closing the `9.47 ms` vs. ParadeDB `1.21 ms` broad-BM25 gap);
- Optimize ordered-index + JSON-filter Top-N pushdown (`3.43 ms` vs. PG `0.36 ms`) and multi-index
  concurrent checkout throughput (`311` vs. PG `582 tx/s`) (`ISS-egeb`).

Hosted server operations, decoupling `demo-shop` over `pgwire`, and production cloud deployment are
tracked separately in `MS-0024`.

Exit criteria and a protocol are set with the user before the milestone becomes active.
