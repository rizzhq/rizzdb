---
id: IS-nw6x
title: "Upgrade benchmark/reference engines (DuckDB v2.0.1, PG 19, SQLite 3.55, roaring 0.12) and re-measure"
status: in-progress
priority: P2
depends: []
created: 2026-12-25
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
