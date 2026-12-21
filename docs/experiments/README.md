# Experiments & Benchmarks

This directory holds comparative benchmark reports, standing comparison tables, and measurement
host records. Historical early-stage reports live in the [archived experiments](../archive/experiments/).

## Key Public Reports

- **[Standing comparison table](comparison-table.md)** — head-to-head scans, OLTP, group commit,
  and mixed workloads against PostgreSQL, SQLite, DuckDB, and ClickHouse.
- **[RizzDB vs. PostgreSQL + extensions](pg-extensions-eval.md)** — containerized HTAP + Search +
  JSON comparison against PostgreSQL 16, ParadeDB (`pg_search`), `pg_duckdb`, and `pg_mooncake`.
- **[Cross-DB e-shop benchmark](eshop-crossdb-results.md)** — live e-shop OLTP + HTAP scenarios
  over TCP `pgwire` vs. PostgreSQL and SQLite WAL.
- **[Engine read comparison](engine-comparison.md)** — detailed single-vCPU read breakdown across
  RizzDB, DuckDB, SQLite, and ClickHouse.

## Raw Benchmark Output & Run Manifest

Raw benchmark output files are stored outside git in the benchmark results bucket
(`gs://jsedlacek-nexdb-bench-results/runs/<run>/<file>`; see [Measurement Host on Google Cloud](../bench-gcp.md)):

- **Fetch a run:** [`scripts/bench/fetch-run.py`](../../scripts/bench/fetch-run.py) `<run> [DEST]` downloads raw files through the bench
  gateway (defaults to git-ignored `docs/experiments/raw/<run>/`).
- **Run manifest:** [`runs.tsv`](runs.tsv) records every archived file (`run`, `file`, `bytes`,
  `sha256`). Regenerate it with [`scripts/bench/manifest.py`](../../scripts/bench/manifest.py) after launching a measurement run, and
  verify a local download with [`scripts/bench/verify-raw.py`](../../scripts/bench/verify-raw.py).
- **Historical links:** Older results documents may contain relative `raw/...` links from before
  raw output moved out of git (last snapshot with `raw/` in git: `e6cafb53`).
