---
id: ISS-4v9c
title: "Harden pg_extensions_bench.py methodology: confirmed commits, matched memory boundaries, fingerprints, and search relevance"
status: planned
priority: P1
milestone: MS-0022
depends: []
created: 2026-12-12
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

## Tests

- Unit tests in `scripts/tests/` verifying:
  - exhausted checkout retries are excluded from confirmed commit throughput/latencies and flagged
    explicitly;
  - post-run inventory / order-header / order-line reconciliation catches deliberate mismatches;
  - agreement verification fails when any participating system omits a fingerprint;
  - relevance scoring computes exact precision/NDCG/hit metrics on fixture inputs.
- `scripts/check-scripts.py` green.
