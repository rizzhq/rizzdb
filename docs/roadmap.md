# RizzDB Roadmap

The direction: the milestone the work is on now, the next ones, and later ones. Each milestone
is a record in [milestones/](milestones/README.md) with its goal, its exit criteria and its
protocol; its issues are in [issues/](issues/README.md) (`milestone: MS-NNNN`). This page is
written by hand and changed when the user moves the work to another milestone.

```bash
scripts/records.py milestone list --all             # every milestone and its state
scripts/records.py issue list --milestone active    # the active milestone's issues
scripts/records.py issue next                       # what to work on
```

## Now

- [MS-0017 — Demo polish, engine Top-N lookup join, and Preact UI](milestones/0017-demo-polish-engine-top-n-lookup-join-and-preact.md):
  engine streaming PK lookup join with `ORDER BY ... LIMIT` pushdown (`ISS-0147`), OTel
  root-span detection under external `traceparent` + small-data Overview + Telemetry Dock UX
  (`ISS-0148`), DB-backed global FTS suggest / auto demo customer / clean category reset / Admin
  pagination (`ISS-0149`), and shared Preact + TypeScript + Vite UI migration (`ISS-0150`).
- [MS-0014 — Performance quick wins, storage compression and footprint](milestones/0014-performance-quick-wins-storage-compression-and.md)
  *(in execution, planned pending MS-0017 close)*: per-column `DESC` ordered indexes (`ISS-0134`),
  FSST + RLE column compression (`ISS-0135`), LZ4/Zstd + prefix compression for row/index runs
  (`ISS-0136`), `MIN`/`MAX` from index ends (`ISS-0074`), `IN` on ordered indexes (`ISS-0097`),
  `ORDER BY` aggregates (`ISS-0137`), pgwire `IN` optimization (`ISS-0138`), CTE filter pushdown
  (`ISS-0121`), and scan quick wins (`ISS-0083`, `ISS-0103`, `ISS-0113`).

## Next

- [MS-0018 — Cooldown: stability, dependency audit, architecture review, and codebase hygiene](milestones/0018-cooldown-stability-dependency-audit-architecture.md):
  fix live CI/Nightly failures & fast-tier flakes (`ISS-tcst`), closeout/CI/tooling/docs/branch
  hygiene (`ISS-cfqn`), direct & transitive dependency audit (`ISS-4kap`) + cleanup (`ISS-bkrf`),
  independent architecture/ADR/README review (`ISS-jqcp`), and targeted splits of oversized
  production (`ISS-92d3`) and test (`ISS-2jy4`) modules.
- [MS-0015 — Full-text search and facets at Tantivy scale](milestones/0015-full-text-search-and-facets-at-tantivy-scale.md):
  $O(\text{terms})$ incremental FTS updates (`ISS-0139`), lazy disk-backed FST & posting blocks
  for sub-5 ms open (`ISS-0140`), Block-Max WAND exact top-K BM25 (`ISS-0141`), FST Levenshtein
  typo search & SQL FTS syntax (`ISS-0142`).
- [MS-0016 — Observability OTel rollups, ingest and time-series compression](milestones/0016-observability-otel-rollups-ingest-and-time.md):
  SQL-pushed OTel `overview()` rollup (`ISS-0143`), batched OTLP ingest & adaptive WAL sizing
  (`ISS-0144`), delta-of-delta timestamp/metric encoding & Zstd (`ISS-0145`).
- [MS-0009 — Verification gaps closed](milestones/0009-verification-gaps-closed.md): crash
  loops with concurrent writers, fuzzing, more loom models, fault injection.

## Later

- [MS-0010 — Scaling on one node and beyond](milestones/0010-scaling-on-one-node-and-beyond.md):
  parallel scan execution (`ISS-0016`), pipelined multi-way joins and spilling (`ISS-0019`,
  `ISS-0105`), whole-buffer SIMD `LIKE` & zero-copy high-card text `GROUP BY` (`ISS-0146`),
  partitions, replication.
- [MS-0011 — Extensions](milestones/0011-extensions.md): new index families, an extension
  framework, serializable isolation.

## Done

- [MS-0001](milestones/0001-p0-storage-correctness-prototype.md) to
  [MS-0004](milestones/0004-p3-consolidation.md): P0–P3, from the storage prototype to the
  consolidated HTAP engine; [MS-0005](milestones/0005-p4-query-engine-and-server.md) (P4) was
  dropped for this plan. Their plans and decision logs are in [archive/](archive/).
- [MS-0006 — The demo on Cloud Run is fast and robust](milestones/0006-demo-fast-and-robust.md):
  closed on 2026-12-04; four of five criteria met, the cold start missed by one start of 60.
- [MS-0008 — Measured against PostgreSQL, SQLite and DuckDB](milestones/0008-measured-against-postgresql-sqlite-and-duckd.md):
  closed on 2026-12-06; C1–C5 met across scans, serving, writes, 32-writer group commit, and
  mixed loads against DuckDB, SQLite, and ClickHouse (PostgreSQL standing table ISS-0013
  moved to MS-0007).
- [MS-0007 — Real clients over the wire](milestones/0007-real-clients-over-the-wire.md):
  closed on 2026-12-06; E1–E5 met (pgwire Extended Query + TLS/auth/timeouts/backup/metrics
  verified with `psycopg`, `tokio-postgres`, and `sqlx`; `Session::read_at`/`sync`; SQL
  expression aggregates & `IF NOT EXISTS`; and GCE standing comparison table against PG 15.20,
  SQLite 3.46.0, and DuckDB v1.5.6/v1.1.3).
- [MS-0012 — Observability and OTel analytics with Monitoring UI](milestones/0012-observability-and-otel-analytics-with-monitoring.md):
  closed on 2026-12-06; E1–E4 met (`rizzdb-otel` OTLP/HTTP JSON ingest on column-primary tables,
  retention, GCP Monitoring-style UI, and live demo-shop dogfooding at `/monitoring`).
- [MS-0013 — Complete e-shop with administration and cross-DB benchmark](milestones/0013-complete-e-shop-with-administration-and-cross-db.md):
  closed on 2026-12-06; E1–E4 met (complete e-shop storefront + 6-tab `/admin` console over
  live RizzDB tables, verified under hot-SKU contention and Playwright walkthrough, plus 3-way
  cross-DB benchmark against PostgreSQL 16 and SQLite WAL with `results_agree = true`).
