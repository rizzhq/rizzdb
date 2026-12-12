---
id: MS-0022
title: "Search and HTAP parity vs. PostgreSQL + extensions"
status: active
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

## Exit criteria

1. **E1 — Hardened benchmark methodology (`ISS-4v9c`):**
   - `scripts/bench/pg_extensions_bench.py` records checkout latency and throughput exclusively from
     confirmed commits, reports exhausted retries and errors separately, and runs a post-benchmark
     reconciliation asserting exact inventory, order-header, and order-line consistency on every
     participating system.
   - All participating engines (including RizzDB) run inside identically constrained Docker
     containers with identical memory sampling intervals, capturing peak memory during steady-state
     queries as well as active backup and compaction phases.
   - Result-agreement verification fails if any participating engine omits a fingerprint, and the
     harness evaluates judged top-10 search relevance (frequent, multi-term/phrase, typo, and
     zero-hit queries).
   - Covered by unit tests in `scripts/tests/` and green `scripts/check-scripts.py`.
2. **E2 — True per-document TF BM25 and phrase search (`ISS-c0mf`):**
   - Persistent `.fts` format (`ADR-0046` amendment) stores compact per-document term frequencies
     (`tf`) and position lists for exact phrase search (`"exact phrase"`), computing true Okapi BM25
     ($k_1 = 1.2, b = 0.75$) with field length normalization under exact Block-Max WAND.
   - Differential tests prove bit-identical top-K results between Block-Max WAND and full-corpus
     brute-force Okapi BM25 across single-term, multi-term, repeated-term (`tf > 1`), and phrase
     queries (including updates, deletes, compaction, and crash/reopen).
   - On the judged top-10 relevance suite, RizzDB achieves NDCG@10 / P@10 parity with ParadeDB
     (`pg_search` / Tantivy) and zero false hits on zero-hit queries, without regressing lazy open
     heap or exceeding `< 0.5 ms/doc` incremental update cost.
3. **E3 — FTS Top-K BM25 pushdown with deterministic tie-breaker (`ISS-t53m`):**
   - `ORDER BY bm25() DESC, id ASC LIMIT K` (and trailing tie-breakers) uses Block-Max WAND Top-K
     pushdown instead of materializing and sorting all matches, with parity tests against full-scan
     sorting.
   - On the 400k-row benchmark, `fts_broad_bm25` (`'pro'`, top 20) drops from the `9.47 ms` baseline
     to `< 1.5 ms` warm p50 (ParadeDB baseline `1.21 ms`) without regressing `fts_2term_bm25` or
     `fts_plus_facets`.
4. **E4 — Ordered-index + JSON-filter Top-N and multi-index concurrent checkout (`ISS-egeb`):**
   - `json_attr_filter` (`category_id = 1 AND specs->>'display' = 'oled' ORDER BY price_cents ASC,
     id ASC LIMIT 20`) combines ordered-index streaming with early-exit JSON filtering/bitmap
     evaluation under `LIMIT`, dropping from the `3.43 ms` baseline to `< 0.6 ms` warm p50 (PG 16
     baseline `0.397 ms`).
   - 8-client concurrent checkout over multi-index column-primary tables improves from `311.0 tx/s`
     (p99 `86.6 ms`) to `>= 480 tx/s` confirmed commits with `p99 < 40 ms` (ParadeDB baseline
     `503.6 tx/s`, PG 16 `581.6 tx/s`), and `oltp_product_update_1c` p99 drops from `21.9 ms` to
     `< 10 ms`, with 100% post-run business-state reconciliation.
5. **E5 — Full 5-way head-to-head re-verification and green closeout:**
   - Re-run hardened `scripts/bench/pg_extensions_bench.py` head-to-head against PostgreSQL 16,
     ParadeDB (`pg_search`), `pg_duckdb`, and `pg_mooncake` (all containerized with matched limits),
     and update [pg-extensions-eval.md](../experiments/pg-extensions-eval.md) with the new numbers,
     container memory profiles, reconciliation verdicts, and judged relevance results.
   - All 4 issues (`ISS-4v9c`, `ISS-c0mf`, `ISS-t53m`, `ISS-egeb`) are `done`, push CI passes on
     every commit, full `nightly.yml` passes on the milestone's final code commit, and open entries
     in [docs/suggestions.md](../suggestions.md) are triaged at milestone close.

## Protocol

- **Order of work:** `ISS-4v9c` -> `ISS-c0mf` -> `ISS-t53m` -> `ISS-egeb` -> final 5-way benchmark
  re-verification and milestone closeout review.
- **Benchmark harness:** `scripts/bench/pg_extensions_bench.py` on the local 2-vCPU Linux host with
  Docker Engine (`50,000 products`, `100,000 orders`, `250,000 order_items`), running one engine at
  a time inside identically resource-limited Docker containers (`rizzdb`, `pg16`, `paradedb`,
  `pg_duckdb`, `pg_mooncake`), recording confirmed-commit throughput, post-run reconciliation,
  mandatory fingerprints, judged top-10 search relevance, and container memory across steady-state,
  backup, and compaction phases. All engine improvements must be general (no query, schema, or
  dataset special cases).
- **Per-issue verification:** `scripts/check-closeout.py --fast`, `scripts/check-scripts.py` (when
  touching `scripts/`), targeted `tests/diff` / `loom` checks where applicable, and
  `scripts/watch-ci.py` after each push.
- **Independent review:** fresh-subagent code review on persistence/format changes (`ISS-c0mf`) and
  concurrency/write-path changes (`ISS-egeb`).
- **Closeout gate:** full `gh workflow run nightly.yml` green on the milestone's final code commit
  before moving `MS-0022` to `in-review`.

## Scope

- **In scope:** hardening `scripts/bench/pg_extensions_bench.py` (`ISS-4v9c`), true per-doc TF BM25
  and exact phrase search in `USING FULLTEXT` + `.fts` format upgrade (`ISS-c0mf`), Block-Max WAND
  Top-K BM25 pushdown with trailing tie-breakers (`ISS-t53m`), ordered-index + JSON-filter Top-N
  pushdown and multi-index column-primary concurrent write optimization (`ISS-egeb`), and the
  5-way re-evaluation report in `docs/experiments/pg-extensions-eval.md`.
- **Out of scope:** Kubernetes probes, graceful `SIGTERM`, GCS backup/restore, `demo-shop`
  decoupling, and GCP production deployment (`MS-0024`); intra-query parallel morsel execution
  (`MS-0010`); streaming replication and PITR (`MS-0025`).

