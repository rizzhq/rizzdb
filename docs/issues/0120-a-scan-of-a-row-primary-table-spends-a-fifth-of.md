---
id: ISS-0120
title: "A scan of a row-primary table spends a fifth of its time in the checksum of its blocks"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0107
created: 2026-12-05
---

# ISS-0120 — A scan of a row-primary table spends a fifth of its time in the checksum of its blocks

## Goal

- ISS-0107's profile after ISS-0047 and ISS-0086: a full scan of the comparison's
  row-primary table (1M rows of 16 columns, `SELECT SUM(amount)`, 220 ms) spends 23 % of
  its samples in the CRC-32C of its blocks. A build without the check takes 174 ms: the sum
  costs 45 ms, about 7 GB/s over the blocks as the scan meets them. The `crc32c` crate
  computes it with the processor's CRC instruction in three streams; a sum by carry-less
  multiplication (the `crc-fast` crate) gives the same value at 40 to 60 GB/s on buffers of
  2 to 64 KiB on this machine (`crc32c`: 13 to 17).
- The class: every read of a block or chunk that is not in the block cache (a scan of a
  table larger than the cache, row-primary or column-primary, a cold point read), every
  flush and compaction (each block's sum is computed when it is written).
- When closed: the run files' sums (blocks, chunks, row groups, footers) are computed by
  the faster implementation, with the same values (no format change: files written before
  and after are read by both); figures before and after on the comparison's scans.

## Behavior

- `rizzdb-lsm` computes CRC-32C through one function (`sum::crc32c`), implemented by
  `crc-fast` (CRC-32/ISCSI: the same polynomial, reflection and final XOR as the `crc32c`
  crate; carry-less multiplication where the processor has it, a table otherwise). Every
  sum of the crate's files goes through it: a block's and a chunk's check and write, a
  row group's, the footer and the metadata.
- No change of a file, an error or a check: the same bytes pass and fail.
- The other crates' sums (the WAL, the manifest, the index files) stay on `crc32c`: none
  is on a measured path here.
- New dependency: `crc-fast` 1.x (MIT or Apache-2.0), with `default-features = false` and
  `std`; it brings `digest`, `crypto-common`, `generic-array`, `typenum`, `spin` and,
  for the build, `version_check`. It contains `unsafe` (the SIMD intrinsics), as `crc32c` does; this
  repository's code gains none.

## Tests

- `rizzdb-lsm` `sum::tests::the_sum_is_crc32c`: the standard check value, and equality
  with the `crc32c` crate for every length from 0 to 1100 and around 4 KiB and 64 KiB, at
  three alignments.
- The crate's tests build and corrupt blocks and chunks with the `crc32c` crate (now a
  dev-dependency): every existing format and corruption test is a test of the equality.

## Outcome

- Delivered as specified: `rizzdb-lsm`'s sums go through `sum::crc32c` (`crc-fast`,
  CRC-32/ISCSI); the values and the files are unchanged.
- Measured on the comparison's data (1M rows, this session's machine, release build, two
  interleaved runs of 5, the minimum; before → after):
  - row-primary, `SELECT SUM(amount)`: 217 → 178 ms; the twelve statements of the scan
    class each lose about 40 ms (228 → 184, 265 → 224, 411 → 367);
  - point and serving statements: unchanged (their blocks are in the cache);
  - the sum alone on buffers of 2 to 64 KiB: 13 to 17 GB/s → 40 to 65 GB/s.
- What is left of the row-primary scan's 178 ms is in ISS-0107's notes (the read 17 %, the
  decode 26 %, the walk of every row 12 to 18 %, the decode mode 10 %).
- Gates: the pre-push checks (1422 tests) and the full checks' nextest (1635 passed), doc
  tests, the differentials in release, clippy in release, rustdoc with all features, the
  column-primary and the tiny-LSM runs (the latter with the known failure of ISS-0080).
  Not run: loom, `check-bench-plain.py`, each crate's own `cargo check` (only
  `rizzdb-lsm`'s, which passes), rustdoc without features, shellcheck.
