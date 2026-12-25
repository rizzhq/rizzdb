# Experiments & Benchmarks

Comparative benchmark reports, point-in-time evaluations, and measurement host records. Early
historical reports live in [`../archive/experiments/`](../archive/experiments/).

## Standing Reports

- **[Standing comparison table](comparison-table.md)** — head-to-head scans, OLTP, group commit,
  and mixed workloads against PostgreSQL, SQLite, DuckDB, and ClickHouse.
- **[RizzDB vs. PostgreSQL + extensions](pg-extensions-eval.md)** — containerized HTAP + Search +
  JSON comparison against PostgreSQL 19, ParadeDB (`pg_search`), `pg_duckdb`, and `pg_mooncake`.
- **[Cross-DB e-shop benchmark](eshop-crossdb-results.md)** — live e-shop OLTP + HTAP scenarios
  over TCP `pgwire` vs. PostgreSQL and SQLite WAL.
- **[Engine read comparison](engine-comparison.md)** — single-vCPU read breakdown across RizzDB,
  DuckDB, SQLite, and ClickHouse.

## Point-in-Time Issue Audits

- [GCE 5-engine `compare-write` post-`IS-rnb6`/`IS-8b42` vs DuckDB 2.0.1 / chDB 4.6.0 (`IS-45ke`)](is-45ke-compare-results.md)
- [GCE standing comparison run vs PG 19 / SQLite 3.55 / DuckDB v2.0.1 (`IS-nw6x`)](is-nw6x-standing-results.md)
- [GCE 1M-row catalog comparison vs PG 19 / DuckDB v2.0.1 (`IS-nw6x`)](is-nw6x-catalog-results.md)
- [GCE 5-engine `compare-write` vs DuckDB 2.0.1 / chDB 4.6.0 (`IS-nw6x`)](is-nw6x-compare-results.md)
- [Multi-domain performance audit](perf-audit-2026-12.md)
- [GCE standing comparison run (Protocol v1)](issue-13-results.md)
- [Point-in-time measurement (`IS-jcnp`)](is-jcnp-results.md)
- [Point-in-time measurement (`IS-pygb`)](is-pygb-results.md)

## Raw Benchmark Output & Run Manifest

Raw benchmark outputs are stored outside git in `gs://rizzdb-bench-results/runs/<run>/`
(see [Measurement Host on Google Cloud](../../project/bench-gcp.md)):

- **Fetch a run:** [`scripts/bench/fetch-run.py`](../../../scripts/bench/fetch-run.py) `<run> [DEST]`
  downloads raw files (defaults to git-ignored `docs/records/experiments/raw/<run>/`).
- **Run manifest:** [`runs.tsv`](runs.tsv) records every archived file (`run`, `file`, `bytes`,
  `sha256`). Regenerate with [`scripts/bench/manifest.py`](../../../scripts/bench/manifest.py) and
  verify local downloads with [`scripts/bench/verify-raw.py`](../../../scripts/bench/verify-raw.py).
