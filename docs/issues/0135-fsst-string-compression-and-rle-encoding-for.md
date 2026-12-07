---
id: ISS-0135
title: "FSST string compression and RLE encoding for column-primary chunks"
status: done
priority: P1
milestone: MS-0014
depends: []
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0034]
---

# ISS-0135 — FSST string compression and RLE encoding for column-primary chunks

## Goal

- Column-primary `.run` files currently have no string compression for `PLAIN` chunks and RLE
  (`Encoding::Rle = 6` in `crates/rizzdb-lsm/src/encoding.rs`) is unimplemented. In Probe C
  ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), 1M `facts` take `283.9 MiB`
  on RizzDB-col vs `138.0 MiB` on DuckDB and `88.3 MiB` on ClickHouse, with `5.09×` raw zlib-1
  headroom (`55.3 MiB`); on 10M `order_lines` (`issue-13-results.md`), RizzDB takes `666.3 MiB`
  vs DuckDB `185.0 MiB` (3.6×).
- Reference: `refs/fsst/fsst.h` / `refs/fsst/fsst.cpp` (random-access symbol-table string
  compression), `refs/duckdb/src/storage/compression/dict_fsst.cpp`, `refs/duckdb/src/storage/compression/rle.cpp`.
- When closed: column run format supports FSST-compressed text/JSON chunks (with single-value
  random access and equality/prefix evaluation) and `Encoding::Rle` for sorted/low-run integer and
  boolean columns, reducing column-primary disk size by ≥ 2.5× without regressing warm scan speed.

## Outcome

- Added pure safe Rust FSST symbol-table trainer, encoder, and fixed-8-byte-store random-access
  decoder in `crates/rizzdb-lsm/src/fsst.rs` (adapted from `refs/fsst/libfsst.hpp`,
  `refs/fsst/libfsst.cpp`, and `refs/fsst/fsst.h`).
- Implemented three value-chunk encodings in `crates/rizzdb-lsm/src/encoding.rs` (and amended
  `ADR-0034`):
  - `Encoding::Rle = 6` (`I64`, `Bool`): `runs u32 | FOR_u64(runs) ends | FOR_i64(runs) values`
    (or `first u8` for alternating `Bool` runs), with O(log runs) random access, linear run-wise
    `decode_range`, and canonical merged-run + G12/G13 verification.
  - `Encoding::Fsst = 7` (`Text`, `Json`, `Bytes`): `FsstTable | FOR_u64(q + 1) offsets | bytes`,
    with O(1) random-access single-string decompression and scratch-reusing `select_text` /
    `decode_range` paths.
  - `Encoding::DictFsst = 8` (`Text`, `Json`, `Bytes`): `k u32 | FsstTable | FOR_u64(k + 1)
    offsets | bytes | width u8 | packed(q codes)`, reusing every `DictText` optimization
    (`text_dict_after` deduplication across groups, `decode_codes`, per-entry `LIKE` masks, and
    G13 zone derivation).
- Accounted for `Arc<FsstTable>` heap memory in `ValueChunk::extra_heap_bytes` /
  `CheckedChunk::charge` (`crates/rizzdb-lsm/src/group.rs`), verified by
  `chunk_charge_matches_its_allocation`.
- **Measured (local release `rizzdb-sqlbench`, Probe C 1M `facts` + `1k dims` + `100k big_dims`):**
  - Column table `.run` size: **`148.28 MiB → 53.20 MiB` (`2.79×` smaller)**; total disk
    `283.85 MiB → 188.77 MiB` (remaining `133.56 MiB` is uncompressed ordered index `.run` files,
    targeted by `ISS-0136`). Load time `9.07 s → 9.51 s`.
  - Warm scans (zero regression; text scans improved):
    - `high_card_text_groupby_50k`: **`538.52 ms → 321.88 ms` (`1.67×` faster)** via `DictFsst`
      code batching
    - `like_long_json_text`: `859.82 ms → 847.96 ms`
    - `order_by_large_limit_10k`: `52.83 ms → 51.49 ms`
    - `min_max_indexed_ts`: `4.05 ms → 4.21 ms`
  - **Out-of-benchmark generalization (200K sorted telemetry rows with runny `tenant`/`region_ok`
    and unique URLs):** raw TSV `24.58 MiB → 11.49 MiB` column `.run` (`2.14×`), `GROUP BY
    region_ok` `0.66 ms`, `url LIKE '%/orders/00042%'` `27.01 ms`.

