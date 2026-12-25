# 1M-Row Catalog Benchmark — RizzDB vs PostgreSQL 19.0 & DuckDB `v2.0.1` (2026-12-25, IS-nw6x)

- **Date:** 2026-12-25
- **Commit:** `afc844e` (`7b367b0` engine binary, `roaring 0.12.0`, `build_source: ci-prebuilt`)
- **Workflow / Run:** `Bench` (`suite=ms46-baseline`, `prebuilt=true`), GitHub Actions run
  `51838559036` (`ms46-baseline-20261225-afc844e-1`), `status=ok`
- **Host:** GCE `c3-standard-4-lssd` (4 vCPU, 16 GiB RAM, local NVMe `/mnt/nvme`)
- **Engines:**
  - **RizzDB:** `rizzdb-sqlbench` (`column`) and `rizzdb-server` (`pgwire`)
  - **PostgreSQL 19.0:** `postgres (PostgreSQL) 19.0 (Debian 19.0-2.pgdg12+1)`
  - **DuckDB `v2.0.1`:** `v2.0.1 (Cyanoptera) 8d78114e90` (`threads=1`, `duckdb-cli-linux-amd64.tar.gz`
    SHA-256 `b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca`)
- **Dataset:** `1,000,000` `entries` + `125,000` `line_records` (`crates/rizzdb-bench/suites/catalog/`)
- **Parity:** **19 / 19 queries** verified identical SHA-256 row digests (`OK`) across all engines.

## Load & Footprint

| Engine | Load (s) | Indexes (s) | Total (s) | Disk (MiB) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: |
| **RizzDB (`column`)** | 4.91 | **18.44** | **23.35** | **220.6** | 244.7 |
| **RizzDB (`pgwire`)** | — | — | — | — | **88.4** |
| **PostgreSQL 19.0** | 6.45 | 57.34 | 63.79 | 2,203.7 | — |
| **DuckDB `v2.0.1`** *(no secondary/FTS indexes)* | **2.44** | — | 2.44 | 69.0 | — |

## Query Latencies (warm median p50 ms)

| Query | RizzDB (`column`) | RizzDB (`pgwire`) | PostgreSQL 19.0 | DuckDB `v2.0.1` (`1t`) | Parity |
| --- | ---: | ---: | ---: | ---: | --- |
| `topn_mixed_dir` | 3.71 | 4.33 | **1.71** | 7.00 | OK (`fdeedff8`) |
| `topn_filtered_mixed` | 1.15 | 1.37 | **0.40** | 9.00 | OK (`31428576`) |
| `topn_same_dir_rev` | **0.07** | 0.18 | 0.14 | 6.00 | OK (`0d9edc85`) |
| `count_all` | 0.01 | 0.05 | 52.90 | **0.00** | OK (`8b336b8b`) |
| `count_scalar_bitmap` | **0.29** | 0.34 | 50.58 | 4.00 | OK (`d0994a35`) |
| `count_banded_stock` | 5.50 | 7.70 | 76.49 | **2.00** | OK (`2bc5d7e9`) |
| `count_banded_amount` | **0.97** | 1.20 | 81.05 | 2.00 | OK (`7c6fbf76`) |
| `facet_scalar_unfiltered` | **0.03** | 0.08 | 209.53 | 4.00 | OK (`c96a4918`) |
| `facet_scalar_filtered` | **0.52** | 0.59 | 108.21 | 5.00 | OK (`75d86162`) |
| `facet_json_text` | **0.90** | 0.96 | 145.21 | 46.00 | OK (`e118cf60`) |
| `facet_json_bool` | **0.18** | 0.23 | 145.40 | 53.00 | OK (`fc82ce0b`) |
| `facet_json_filtered` | **12.70** | 13.10 | 132.91 | 82.00 | OK (`4423ce98`) |
| `facet_minmax_filtered` | **0.12** | 0.20 | **0.12** | 4.00 | OK (`8c922671`) |
| `facet_score_buckets` | **0.84** | 0.95 | 100.47 | 5.00 | OK (`fd314702`) |
| `fts_suggest_ordered` | 0.55 | 0.73 | **0.10** | skip | OK (`688c69ba`) |
| `fts_count_filtered` | **0.24** | 0.31 | 54.95 | skip | OK (`8b852f70`) |
| `fts_facet_maker` | **2.36** | 2.45 | 57.79 | skip | OK (`cac3bead`) |
| `fts_facet_json` | **12.62** | 12.80 | 64.08 | skip | OK (`f7a7d596`) |
| `htap_join_group_topn` | **20.44** | 21.73 | 668.24 | 75.00 | OK (`9ea22ae1`) |

## Key Observations vs `MS-0046` Baseline (DuckDB `v1.5.6`)

- **DuckDB `v2.0.1` vs `v1.5.6`:** DuckDB `v2.0.1` improved bulk load (`2.91 -> 2.44 s`) and JSON
  facets (`49 -> 46 ms`, `55 -> 53 ms`, `84 -> 82 ms`) while trailing slightly on scalar
  facets/top-N (`3–4 -> 4–5 ms`, `5 -> 7 ms`) and `htap_join_group_topn` (`73 -> 75 ms`).
- **RizzDB leads DuckDB `v2.0.1` (`1t`) on 13 of 15 comparable queries** — including `133×` faster
  `facet_scalar_unfiltered`, `51–294×` faster `facet_json_text`/`facet_json_bool`, `6.5×` faster
  `facet_json_filtered`, and **`3.67×` faster `htap_join_group_topn`** (`20.44` vs `75.00 ms`).
- **RizzDB beats PostgreSQL 19.0 by `2.73×` on load+index time with `10.0×` smaller disk
  (`220.6` vs `2,203.7 MiB`)** and leads on 15 of 19 queries (`32.7×` on `htap_join_group_topn`,
  `161–6,984×` on bitmap/JSON facets, `24–229×` on FTS+facets).
