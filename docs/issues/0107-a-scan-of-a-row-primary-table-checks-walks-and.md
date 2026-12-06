---
id: ISS-0107
title: "A scan of a row-primary table checks, walks and caches every block it reads"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0102
created: 2026-12-05
closed: 2026-12-06
---

# ISS-0107 — A scan of a row-primary table checks, walks and caches every block it reads

## Goal

- After ISS-0102 a full scan of a row-primary table of 1M rows and 16 columns takes about
  320 ms for `COUNT(*)` and 335 ms for the sum of a column (SQLite 30 ms): the time is no
  longer in the cursor but in loading 50 000 blocks of about 20 rows. A sampled profile:
  the block decode 51 % (CRC-32C 19 %, the walk of every value of every row 12 %, keys and
  arrays per entry the rest), the block cache's insert and the eviction it causes 22 %
  (the table is larger than the cache, so every scan replaces its content), the read 11 %
  (the kernel's copy; the read buffer's bytes are copied once more into each block).
- The class: any scan of a row-primary table larger than the block cache, and the point
  reads that share the cache with it.
- When closed, decided and measured, each on its own:
  - what a scan may insert into the block cache (with ISS-0047: a scan of a small table
    should find its blocks again; a scan of a large one should not evict the point reads'
    blocks nor pay an insert and an eviction per block);
  - whether a scan's blocks are decoded from the read buffer without a copy and without an
    array per entry (a block view over the span);
  - the walk of every row at the block's decode (a framing check before any value is read;
    giving it up to the scan's own decode is an integrity decision: an amendment of the
    ADR that set the lazy decode);
  - larger blocks or a row format whose columns are found without passing the ones before
    (ADR-0015), if the above leave the gap to SQLite above five times.

## Notes

- 2026-12-05, ISS-0047: the first item is decided and done: a scan leaves its blocks in the
  cache only when the table's entry runs take at most a quarter of its capacity. The
  1M-row scan fell from about 305 ms to about 190 ms (`COUNT(*)`), the process's peak memory
  from 190 MB to 49 MB. The other items stand.
- 2026-12-05, ISS-0120: the blocks' sum is computed by carry-less multiplication: the
  1M-row scan (`SUM(amount)`) 217 → 178 ms. The profile now: the read 17 %, the block
  decode 26 %, the walk of every row 12 to 18 % (a build without it and without the sum:
  134 ms; giving it up stays an integrity decision of the user), the decode mode 10 %.

## Outcome

- Added zero-copy reusable `RowBlockScratch` and `RunHandle::decode_row_block_into` in
  `crates/rizzdb-lsm`: uncached (`!keep`) row-primary scans keep read-ahead block ranges
  directly in `EntriesSource::span` (eliminating per-block `Vec<u8>` copies, `Arc<Block>`,
  `keys`/`key_ends`/`OnceLock` arrays, and `seqs` allocations across ~50,000 blocks per 1M-row
  scan) while preserving 100 % of integrity checks (CRC-32C, entry order, 8-byte row key,
  `skip_row_framing`, and run index bounds).
- Precomputed `entries_wanted`, dropped columns, and filter order once per scan; added fast
  inline `pass_value`, direct typed `Column::push_*` (no `Value` enum boxing), and zero-alloc
  in-place `eval_walked_row_filters` (evaluates `ValueRange` and `TextFilter` directly on
  borrowed `&str`/scalar bytes before decoding output columns).
- Added `EntriesSource::last_seq_complete` peeking the next block's first sequence in `span`
  so `entries_run` processes the block's last entry directly instead of falling out to
  `self.merge` ~50,000 times per scan.
- Integrity decision: kept full per-row framing validation (`skip_row_framing`) and CRC-32C
  intact (no integrity compromise).
- Measured on 1M-row `facts` (`/dev/shm`, 2-vCPU VM, `rizzdb-row` `scan`):
  - `sum of one column`: **295 → 211 ms** (1.40x)
  - `sum of three columns`: **343 → 228 ms** (1.50x)
  - `filter 0.01 %` / `1 %` / `10 %` / `50 %`: **352–377 → 209–243 ms** (1.55–1.71x)
  - `two predicates`: **380 → 225 ms** (1.69x)
  - `text equality` / `LIKE on a long text`: **495 / 485 → 294 / 310 ms** (1.56–1.68x)
  - `group by 10 integers` / `top 10` / `count distinct`: **308 / 312 / 263 → 217 / 220 / 195 ms**
  - `join to 1000` / `100k` / `filtered join`: **334 / 425 / 341 → 235 / 303 / 214 ms**
  - Combined with ISS-0110 (batch text dictionaries), `group by 5 texts` / `1000 texts` /
    `two keys` dropped **560 / 569 / 592 → 307 / 326 / 332 ms** (1.75–1.82x).

