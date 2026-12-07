---
id: ISS-0136
title: "LZ4/Zstd block compression and key prefix compression for row and index runs"
status: done
priority: P1
milestone: MS-0014
depends: []
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0014, ADR-0029]
---

# ISS-0136 — LZ4/Zstd block compression and key prefix compression for row and index runs

## Goal

- Row-primary, key-tree, and ordered-index `.run` files (`crates/rizzdb-lsm/src/run.rs`) store
  uncompressed blocks with no key prefix compression and duplicate `RowId.sequence` in ordered
  index entries. Measured disk footprint gaps: OLTP standing table `511–579 MiB` non-WAL vs
  PostgreSQL `272 MiB` and SQLite `125 MiB` (2–4×); Probe B `36.7 MiB` row vs MySQL InnoDB
  `16.1 MiB` and SQLite `9.4 MiB`; Probe C `381.7 MiB` with `5.05×` zlib-1 headroom (`75.2 MiB`).
- Reference: `refs/rocksdb/table/block_based/block_builder.cc` (restart-point key prefix
  compression + LZ4/Zstd blocks), `refs/leveldb/doc/table_format.md`,
  `refs/victoriametrics/lib/mergeset/encoding.go`.
- When closed: row/key/index run blocks support key prefix compression (restart points) and
  configurable fast block compression (LZ4 or Zstd), cutting row-primary and index on-disk size
  by ≥ 2.5× while keeping warm point-read latency within 5 % of baseline.

## Outcome

- Implemented **format 3** (`ENTRIES_COMPRESSED_FORMAT = 3`, `header[17] = 3`) for entries-format
  runs (`Tree::Rows`, `Tree::Keys`, `Tree::Index`), amended in
  [ADR-0014](../adr/0014-lsm-row-store.md):
  - Pure safe Rust LZ4 block compressor and decompressor (`crates/rizzdb-lsm/src/lz4.rs`) with
    bounded output cap and 256-case round-trip + corruption tests.
  - Key prefix compression with restart points every `RESTART_INTERVAL = 16` entries, LEB128
    varints for key lengths, timestamps, row value lengths, and key-tree owners, and omission of
    the redundant 8-byte owner value on `Tree::Index(_)` puts (synthesized from the key's last 8
    big-endian bytes per ADR-0029 decision 2, asserted at write time).
  - Optional LZ4 block compression (bit 31 of the block trailer's `count` field; stored
    uncompressed when LZ4 saves fewer than 4 bytes), default `DEFAULT_BLOCK_BYTES = 16_384`, and
    `RunOptions.compression: BlockCompression` (`Lz4` default, `None` writes legacy format 0).
  - `RunHandle` continues to open legacy format 0 runs (`header[17] = 0`) alongside format 3;
    `Block::decode_v3_owned`, `Block::decode_v3_eager`, and `RowBlockScratch::decode_into_v3`
    materialize into the standard `Block`/`RowBlockScratch` layouts so cached warm point reads
    incur zero decompression overhead.
- Measured (local release `rizzdb-sqlbench`, before = 2026-12 audit):
  - **Probe C (1M `facts`, column):** non-WAL disk dropped `283.85 MiB` (audit) / `188.77 MiB`
    (post-ISS-0135) → **`84.46 MiB`** (`idx+keys` `133.56 → 31.26 MiB`, **4.27×** smaller; total
    column DB **3.36×** smaller, now smaller than both DuckDB `138 MiB` and ClickHouse `88 MiB`);
    load time `9.07 s → 8.70 s`.
  - **Probe C (1M `facts`, row):** non-WAL disk dropped `381.69 MiB` → **`98.11 MiB`** (**3.89×**
    smaller; `rows=66.84 MiB, keys=8.37 MiB, idx=22.89 MiB`); warm `pk_point` `0.018 ms`,
    `idx_point_limit20` `0.059 ms`.
  - **Probe B (50k `products` + 100k `orders`, row):** non-WAL disk dropped `36.68 MiB` →
    **`10.58 MiB`** (**3.47×** smaller; smaller than PostgreSQL `21.73 MiB` and MySQL InnoDB
    `16.06 MiB`, within 12 % of SQLite `9.41 MiB`); warm `pk_product` `0.018 ms`.
  - **Generalization (200k row-primary `assets` + long-URL ordered index):** `33.65 MiB` raw TSV →
    `11.16 MiB` non-WAL (**3.02×** smaller than raw TSV, including PK and URL ordered index).
- Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, and
  `cargo nextest run --workspace --profile ci`.
