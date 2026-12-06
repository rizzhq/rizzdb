---
id: ISS-0093
title: "A full row by key from a column-primary table decodes one value per chunk"
status: done
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
closed: 2026-12-06
---

# ISS-0093 — A full row by key from a column-primary table decodes one value per chunk

## Goal

- `SELECT *` by primary key from a column-primary table of 16 columns takes 1.64 ms warm
  (each repeat another key) against 0.042 ms from a row-primary table and 0.058 ms in SQLite
  ([engine comparison](../experiments/engine-comparison.md)); three columns by key take 0.010 ms. Each column's chunk is located, checked and
  decoded for one value.
- The class: full-row reads by key on column-primary tables; it weighs on which storage is
  the default (ISS-0086).
- When closed: a point read takes one value from a FOR or DICT chunk without unpacking the
  chunk, and the cost per column is measured (locate, check, decode) to say what remains;
  or the issue records why the layout cannot do better. Related: ISS-0082.

## Outcome

- Eliminated full-column allocation and decoding during point reads on column-primary chunks:
  - `ValueChunk::full` / `ValueChunk::full_zoned` (`crates/rizzdb-lsm/src/encoding.rs`) now
    validate G7–G13 in place via `check_all` without materializing a `Column`, `Vec<Value>`,
    or per-row `Arc<str>`s: block-unpacked (64-wide) FOR/offset/code loops, single-pass
    `DictText` check (no `offsets_full` allocation), single whole-buffer SIMD UTF-8 check
    plus non-continuation boundary check for `Plain`/`DictText`, fast canonical `f64` min/max
    for `Float`, and `Zone::of_text_bytes` (`crates/rizzdb-lsm/src/colblock.rs`).
  - `ValueChunk::get` decodes the single requested slot directly for every encoding without
    building a temporary 1-element `Column`.
  - `RunHandle::read_chunk` (`crates/rizzdb-lsm/src/run/fetch.rs`) reads directly into a
    single-allocated `Arc<[u8]>` via `file_read_into`, avoiding `statx` and a copy.
- Measured on 1M-row `facts` (16 columns, ~20,370 rows / 1.15 MiB per row group, `/dev/shm`,
  2-vCPU Linux VM):
  - Cold `SELECT *` by PK (distinct groups): **8.05 ms -> 2.81 ms** median (**1.64 ms** min;
    2.9x–4.9x faster).
  - Warm chunk-cache hit (`SELECT *` on another key in the same group): **0.041 ms** (faster
    than SQLite's 0.067 ms).
  - Warm `RowCache` hit (same key): **0.029 ms**.
  - Per-column cold-group breakdown (median / min): `flag` (2.5 KiB Bool) 0.040 / 0.035 ms,
    `grp` (25 KiB FOR) 0.071 / 0.051 ms, `qty` (13 KiB FOR) 0.090 / 0.059 ms, `pad2` (18 KiB
    FOR) 0.087 / 0.061 ms, `id` (38 KiB FOR) 0.121 / 0.085 ms, `pad4` (23 KiB DictText)
    0.143 / 0.103 ms, `pad1` (76 KiB FOR) 0.202 / 0.102 ms, `score` (163 KiB Float) 0.304 /
    0.090 ms, `pad3` (123 KiB DictText, 8,701 entries) 0.455 / 0.310 ms, `label` (476 KiB
    Plain Text) 0.936 / 0.356 ms. What remains on a cold-group `SELECT *` is inherent to
    reading, CRC-checking, and fully verifying (G7–G13) 1.15 MiB across 16 column chunks of a
    2 MiB row group (`pread64` + `memset` + hardware CRC32C + single-pass check).
- Tests: `full_zoned_rejects_utf8_split_across_offsets` and
  `get_matches_decode_range_across_all_encodings` in `crates/rizzdb-lsm/src/encoding/tests.rs`.
