---
id: IS-nw6x
title: "Upgrade benchmark/reference engines (DuckDB v2.0.1, PG 19, SQLite 3.55, roaring 0.12) and re-measure"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-nw6x — Upgrade benchmark/reference engines (DuckDB v2.0.1, PG 19, SQLite 3.55, roaring 0.12) and re-measure

## Goal

Benchmark scripts and reference tooling lagged behind current upstream releases:

- DuckDB CLI pins in `scripts/bench/gce_startup.py`, `scripts/bench/standing_table.py`, and
  `scripts/bench/catalog_bench.py` stayed on `v1.5.6` because DuckDB v2.0.0+ renamed the Linux
  CLI archive from `duckdb_cli-linux-amd64.zip` to `duckdb-cli-linux-amd64.tar.gz`.
- `tools/standing-driver` pinned `rusqlite = "0.32"` (bundled SQLite `3.46.0`) instead of `0.44`
  (bundled SQLite `3.55.0`), and `scripts/bench/standing_table.py`, `scripts/bench/pg_extensions_bench.py`,
  and `.github/workflows/eshop-crossdb.yml` still targeted PostgreSQL 15/16 and `pgduckdb:16-main`
  instead of PostgreSQL 19 and `pgduckdb:19-main` (`pg_duckdb 1.2.3` with DuckDB `v2.0.1`).
- Workspace and experimental manifests pinned `roaring = "0.10"` (`0.10.12`) instead of `0.12`
  (`0.12.0` with `fearless_simd`).
- `scripts/fetch-refs.py` / `docs/project/references.md` lacked vector/hybrid/PG-extension
  references (`pgvector`, `qdrant`, `lance`, `turso`, `paradedb`, `pg_duckdb`) and had one typo
  in `datafusion/datafusion/common/src/utils/proxy.rs`.

Upgrade all of the above, verify via CI/pre-push checks, and re-measure across GCE (`standing-table`
under a new PG 19 / SQLite 3.55 / DuckDB v2.0.1 protocol table in `comparison-table.md` per user
approval, `ms46-baseline`, `compare-write`), GitHub Actions (`eshop-crossdb`), and local Docker
(`pg_extensions_bench`).

## References

- `refs/roaring-rs/roaring/src/bitmap/inherent.rs` (`RoaringBitmap::try_push`)
- `refs/pgvector/src/hnsw.c`, `refs/qdrant/lib/segment/src/index/hnsw_index/graph.rs`,
  `refs/lance/rust/lance-index/src/vector/hnsw/builder.rs`, `refs/turso/core/storage/btree.rs`,
  `refs/paradedb/pg_search/src/lib.rs`, `refs/pg_duckdb/src/pgduckdb.cpp`

## Outcome

Upgraded all benchmark, reference, and bitmap-engine versions and re-measured across GCE, GitHub
Actions, and Docker:

- **DuckDB `v2.0.1`:** Added `.tar.gz` + `.zip` CLI unpacking and updated pinned `v2.0.1` SHA-256
  (`b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca`) across
  `scripts/bench/gce_startup.py`, `scripts/bench/standing_table.py`,
  `scripts/bench/catalog_bench.py`, unit tests/suite fixtures, and `docs/project/bench-gcp.md`.
- **PostgreSQL 19 & extensions:** Upgraded `scripts/bench/standing_table.py` (PGDG `postgresql-19`),
  `.github/workflows/eshop-crossdb.yml` (`postgres:19`), `scripts/bench/pg_extensions_bench.py`
  (`pg19` + `pgduckdb/pgduckdb:19-main` with `pg_duckdb 1.2.3` / DuckDB `v2.0.1`), and stale PG 16
  comments; fixed `eshop_crossdb.py` `BIGINT` schema, `gce_startup.py` `suite_needs_cargo`, and
  `.github/workflows/bench.yml` container `shell: bash`.
- **SQLite `3.55.0` & `roaring 0.12.0`:** Upgraded `tools/standing-driver` to `rusqlite 0.44`
  (bundled SQLite `3.55.0`), upgraded workspace + experimental `roaring` to `0.12` (`try_push` in
  `pbitmap.rs` and `CONTAINER_SLOT_BYTES = 40` in `tracked_roaring.rs`, verified by all 16
  `CountingAlloc` calibration shapes and full 21-step `check-closeout.py --pre-push`).
- **Reference repos (`refs/`):** Fixed `datafusion/datafusion/common/src/utils/proxy.rs` and added
  `pgvector`, `qdrant`, `lance`, `turso`, `paradedb`, and `pg_duckdb` to `scripts/fetch-refs.py`
  and `docs/project/references.md` (171/171 cited paths verified).
- **Re-measurements recorded:**
  - GCE `standing-table` (`51832736375`, Protocol v2): [`comparison-table.md`](../experiments/comparison-table.md), [`is-nw6x-standing-results.md`](../experiments/is-nw6x-standing-results.md)
  - GCE `ms46-baseline` (`51838559036`): [`is-nw6x-catalog-results.md`](../experiments/is-nw6x-catalog-results.md)
  - GCE `compare-write` (`51838572705`): [`is-nw6x-compare-results.md`](../experiments/is-nw6x-compare-results.md)
  - GHA `eshop-crossdb` (`51833345505`): [`eshop-crossdb-results.md`](../experiments/eshop-crossdb-results.md)
  - Docker 5-way `pg_extensions_bench`: [`pg-extensions-eval.md`](../experiments/pg-extensions-eval.md)
- **Surfaced follow-ups:** Re-measurements uncovered (1) `insert 5000 rows in one statement` hitting
  the `131072`-node AST complexity limit in `compare-write`, and (2) analytical scan regressions vs
  early-December baselines (`sum of three columns` 371 ms, `fts_broad_bm25` 0.79 → 15.41 ms,
  `htap_revenue_by_cat` 10.3 → 35.1 ms).
