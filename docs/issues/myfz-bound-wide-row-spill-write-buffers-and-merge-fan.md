---
id: ISS-myfz
title: "Bound wide-row spill write buffers and merge fan-in under query memory budget"
status: done
priority: P0
milestone: MS-0041
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-myfz — Bound wide-row spill write buffers and merge fan-in under query memory budget

## Goal

Hosted `nightly.yml` run `50391099050` failed `rizzdb-bench::resource statements_stay_within_the_memory_cap_and_the_deadline` on `full`, `lsm-tiny`, and `storage-column` under the `WideRows` workload (96 × 1 MiB rows under an 8 MiB query memory pool and 48 MiB hard heap cap), aborting past 48 MiB on both `JOIN` and `ORDER BY v DESC LIMIT 3`. Two unbounded transient allocations caused the blowup:

1. `SpillFile::flush_chunk` called `self.buf.clear()`, retaining 1–2 MiB `Vec<u8>` capacities on every partition writer (64 concurrent Grace-join partition writers retained 64–128 MiB of idle buffers, and build-side partition writers stayed open while partitioning the probe side).
2. Spilled execution iterators (`Sorted::next`, `SpilledDistinctIter::next_batch`, `FinishedGroupsIter::next`, `SortedAggIter::next`, `read_spill_batch`, `read_owned_spill_batch`) buffered up to `OUT_BATCH_ROWS = 1,024` rows per batch without a byte cap (holding 64 × 1 MiB hidden sort keys before projecting or applying `LIMIT 3`), and `RunSorter::finish` merged with a fixed `MAX_MERGE_FANIN = 16` regardless of row width.

When closed, wide-row spilling in sort, aggregate, distinct, and Grace hash join stays strictly within the query memory budget and hard heap cap on both Row and Column layouts.

## Outcome

- Released oversized `SpillFile` write buffers on flush (`crates/rizzdb-txn/src/txn/spill.rs`): when a flushed chunk exceeds `2 * write_buf_limit`, `self.buf` is replaced with `Writer::new()` instead of `clear()`.
- Bounded wide-row sort merge fan-in and output batch bytes (`crates/rizzdb-exec/src/spill.rs`, `select.rs`, `join.rs`, `aggregate.rs`): added `OUT_BATCH_BYTES = 256 KiB` across spilled sort, distinct, aggregate, and Grace-join batch readers; streamed `Sorted::next` directly into output columns (dropping hidden sort keys per row); finalized build-side Grace-join partition writers before partitioning the probe side; and dynamically bounded `RunSorter` merge fan-in by remaining query memory and `max_row_bytes` (`(rem / 2 / per_run).clamp(2, MAX_MERGE_FANIN)`).
- Added fast unit/SQL regression tests in `crates/rizzdb-txn/src/txn/spill.rs` (`spill_file_releases_oversized_write_buffer_after_flush`) and `crates/rizzdb-query/tests/fast/sql/spill.rs` (`wide_row_sort_and_join_stream_bounded_batches_under_tight_pool`).
- Verified all 3 failing `WideRows` reproducers and the full 400-case `rizzdb-bench::resource` suite on both Row (`RIZZDB_SEED=1280443773741067622`, 68.1 s) and Column (`RIZZDB_SEED=9407870476298377981`, 70.2 s) layouts — 800/800 cases passed with 0 findings.

