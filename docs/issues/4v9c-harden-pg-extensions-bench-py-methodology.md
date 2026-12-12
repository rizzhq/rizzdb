---
id: ISS-4v9c
title: "Harden pg_extensions_bench.py methodology: confirmed commits, matched memory boundaries, fingerprints, and search relevance"
status: done
priority: P1
milestone: MS-0022
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-4v9c — Harden pg_extensions_bench.py methodology: confirmed commits, matched memory boundaries, fingerprints, and search relevance

## Goal

Astra's independent 2026-12-12 assessment ([2026-12-12-astra.md](../reviews/2026-12-12-astra.md),
Section 5) audited `scripts/bench/pg_extensions_bench.py` and identified three methodological flaws
that must be fixed before running `MS-0022`'s head-to-head re-evaluation against PostgreSQL 16,
ParadeDB (`pg_search`), `pg_duckdb`, and `pg_mooncake`:

1. **Count only confirmed commits and reconcile post-run business state:**
   - The checkout retry loop (`scripts/bench/pg_extensions_bench.py`) currently records a latency
     sample even when all five retry attempts fail, and computes throughput from `len(latencies)`,
     permitting overcounting under contention.
   - Fix the driver to record latency and throughput **only** for confirmed commits, report
     exhausted-retry / error counts separately, and run a post-benchmark reconciliation asserting
     exact consistency across product inventory, order headers, and order line items on every
     participating system.
2. **Measure memory at identical container boundaries (including maintenance):**
   - The current sampler compares process high-water RSS on RizzDB against sampled Docker container
     usage on PostgreSQL/extensions.
   - Apply identical container limits and identical sampling intervals across all compared systems
     (including RizzDB), and capture memory during active backup and compaction phases as well as
     steady-state queries.
3. **Require a fingerprint from every participating system and evaluate judged search relevance:**
   - The result-agreement check currently omits systems with missing results instead of failing
     when any participating system lacks a fingerprint, and matching hit counts alone does not
     verify top-10 ranked search quality.
   - Fail the agreement gate if any participating system lacks a fingerprint, and add judged
     top-10 relevance comparisons across frequent queries, typo queries, and zero-hit searches
     against ParadeDB (`pg_search`) / PostgreSQL FTS alongside latency measurements.

## Behavior

- **Confirmed commits & reconciliation:**
  - `run_checkout_tx` updates `products.stock` deterministically (`stock - 2` if `stock >= 2`, else
    `stock + 98` representing `+100` restock minus `2` sold), inserts 1 `orders` row and 2
    `order_items` rows, commits, and returns a `CheckoutDelta` only after `COMMIT` succeeds.
  - `execute_checkout_with_retries` tracks `confirmed_commits`, `failed_tx`, `exhausted_retries`,
    `errors`, and `retries`; failed or exhausted attempts are never appended to commit latency
    samples or included in `wall_tx_sec`.
  - After all OLTP, freshness, and mixed-load phases complete, `reconcile_business_state` queries
    `products`, `orders`, and `order_items` and asserts exact equality on order count, order
    `SUM(total_cents)`, item count, item `SUM(line_total_cents)`, total product stock (`SUM(stock)`
    and `MIN(stock) >= 0`), per-order header-vs-line totals, zero orphan items, and exact 2-line
    cardinalities for every checkout order.
- **Matched container boundaries & maintenance memory:**
  - All engines (including `rizzdb` via `ubuntu:24.04` bind-mounting `target/release/rizzdb-server`)
    run in Docker containers with identical `--memory`, `--memory-swap`, and `--cpus` limits and
    identical `docker stats --no-stream` sampling intervals (`--mem-sample-interval-ms`, default
    `250 ms`).
  - `MemorySampler` records overall peak and per-phase peaks (`setup`, `queries`, `relevance`,
    `oltp_and_mixed`, `compaction`, `backup`), covering explicit post-workload compaction
    (`CHECKPOINT` + `COMPACT TABLE` on RizzDB; `VACUUM ANALYZE` + `CHECKPOINT` on PostgreSQL) and
    backup (`BACKUP TO` on RizzDB; `pg_basebackup` on PostgreSQL) phases.
  - All engines use idiomatic `COPY ... FROM STDIN` bulk loading.
- **Mandatory fingerprints & judged top-10 search relevance:**
  - `verify_fingerprint_agreement` requires every participating engine to report a non-empty
    fingerprint for every required query (`fts_plus_facets`, `json_attr_filter`,
    `htap_revenue_by_cat`, `htap_weekly_funnel`, `htap_join_cat_rev`, `htap_top_products`) and
    fails if any engine omits a fingerprint or disagrees.
  - A deterministic judged relevance suite evaluates top-10 results across frequent single-term,
    multi-term, exact phrase, typo, and zero-hit queries, computing `P@10`, `NDCG@10`, zero-hit
    cleanliness, and latency per query category, plus pairwise top-10 overlap when multiple engines
    run.
  - `main()` exits non-zero if fingerprint agreement or business-state reconciliation fails (still
    writing `--out-json` first).

## Tests

- Unit tests in `scripts/tests/pg_extensions_bench_test.py` verifying:
  - exhausted checkout retries are excluded from confirmed commit throughput/latencies and flagged
    explicitly;
  - post-run inventory / order-header / order-line reconciliation catches deliberate mismatches;
  - container run command applies identical memory/swap/CPU boundaries across RizzDB and PG engines
    and `MemorySampler` captures per-phase peaks including compaction and backup;
  - agreement verification fails when any participating system omits a fingerprint or disagrees;
  - relevance scoring computes exact precision/NDCG/hit metrics on fixture inputs (frequent,
    multi-term, phrase, typo, zero-hit).
- `scripts/check-scripts.py` green.

## Outcome

Delivered as specified:

- **Confirmed commits & reconciliation:** `run_checkout_tx` now returns a `CheckoutDelta` only after
  `COMMIT` succeeds, `execute_checkout_with_retries` excludes failed/exhausted attempts from commit
  latencies and `wall_tx_sec` while reporting `exhausted_retries`, `errors`, and `retries`
  explicitly, and `reconcile_business_state` / `query_reconciliation_state` verify exact post-run
  consistency across `products` stock, `orders` headers, and `order_items` lines.
- **Matched container boundaries & maintenance memory:** all five engines (including `rizzdb` via
  `ubuntu:24.04` bind-mounting `rizzdb-server`) run in Docker with identical `--memory`,
  `--memory-swap`, and `--cpus` limits and identical `250 ms` `docker stats` sampling across
  `setup`, `queries`, `relevance`, `oltp_and_mixed`, `compaction`, and `backup` phases (plus
  uniform `COPY ... FROM STDIN` bulk ingest).
- **Mandatory fingerprints & judged top-10 search relevance:** `verify_fingerprint_agreement` fails
  whenever any participating engine omits or disagrees on any required fingerprint, and the
  deterministic 10-query relevance suite evaluates `P@10`, `NDCG@10`, and zero-hit cleanliness
  across frequent, multi-term, phrase, typo, and zero-hit queries (plus pairwise top-10 overlap vs.
  ParadeDB).
- **Verification (local checks):** `scripts/check-scripts.py` green (ruff, py_compile, shellcheck,
  and all 21 `scripts/tests/*_test.py` suites including `pg_extensions_bench_test.py` in `0.19 s`);
  `scripts/records.py check` green. No ADR required (benchmark harness script only).


