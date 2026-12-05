---
id: ISS-0117
title: "A columnar scan tests every value of a fully checked chunk again, and a filter builds its selection by a branch a row"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0104
created: 2026-12-05
---

# ISS-0117 — A columnar scan tests every value of a fully checked chunk again, and a filter builds its selection by a branch a row

## Goal

- Profiled after ISS-0104 (chunks kept in the cache, so the reads and checksums are gone),
  1M rows, column-primary, one thread:
  - `SELECT SUM(a), SUM(b), MAX(c)` takes 9.4 ms (DuckDB 3.6): 60 % of the samples are the
    decode of FOR integers, and a third of that is not the unpack but a pass over every 64
    values for their minimum and maximum, to test that the values are of the type and that
    `base + delta` does not overflow. A chunk from the cache passed exactly these rules at
    its insert (ADR-0034 decision 5: fully checked).
  - `WHERE flag = true AND qty >= 15` takes 13.4 ms (DuckDB about 4.3): a third of the
    samples build the list of rows a filter keeps, `(0..n).filter(|j| pass[*j]).collect()`,
    a branch a row that a filter keeping about half of the rows mispredicts.
  - In the same profiles, two loops of the executor that take one row after another where
    the rows do not depend on each other: `MAX(c)` over a whole batch is one chain of
    comparisons (0.85 ns a value), and `ORDER BY amount DESC, id LIMIT 10` tests each row
    against the worst kept one through the row list, a branch a row (a quarter of the
    statement).
- The class: every scan of integer, date, decimal or timestamp columns whose chunks are in
  the cache (kept scans, point-read working sets), and every scan with a filter that is
  not evaluated in the unpack loop (a bool, float, text or second predicate).
- When closed: a fully checked chunk's FOR values are decoded without the second test, a
  filter's selection is built without a branch a row, the whole-batch extreme and the
  top-k's rejection of rows take several rows at once, and the issue records the
  comparison's scan statements before and after.

## Behavior

- `ValueChunk::decode_range` and `select_i64` over a FOR slot of a chunk that is
  `Checked::Full`, with no fused check running: the deltas are unpacked and handed out; the
  per-block minimum and maximum and the tests on them are skipped. A structurally checked
  chunk (a scan's own read) is decoded and tested as before. No result changes: a fully
  checked chunk has no value that fails the tests.
- `LsmColumnScan::emit_puts`: the candidates a filter keeps are written unconditionally and
  counted by whether they pass (`kept_of`), for the three shapes of candidates (a bulk
  slice's range, a slice's puts, the rows an earlier filter kept). The same rows in the same
  order.
- `Extremes::accumulate_all` (MIN and MAX without GROUP BY over a batch without NULLs, of
  integers and floats): four extremes side by side, then theirs. The same value: MIN and
  MAX are associative and commutative over a total order (floats by `F64`'s order).
- `TopKOp` (`ORDER BY … LIMIT k` over a scan), once its heap is full and the first key is
  an integer: a batch's rows whose first key is beyond the worst kept one are dropped in
  one pass without a branch a row; the rest go through the heap as before. A sum without
  GROUP BY was tried in four lanes and left as it is (no measurable change).

## Tests

- `rizzdb-lsm` `encoding`: for random FOR chunks of every width (the writer's bytes), the
  fully checked chunk and the structurally checked one of the same bytes decode the same
  values over random cuts, and `select_i64` keeps the same rows and values for random
  bounds.
- `rizzdb-lsm` `colscan`: `kept_of` equals the filter of the candidates, for a range and for
  a list, with none, some and all passing.
- `rizzdb-query` `kernels`: the extreme of a whole column equals the extreme of its values
  (integers at the ends of `i64`, floats with NaN, zeros of both signs and infinities;
  lengths 0 to 13, 63 to 65, 1000; with NULLs; a group that already holds a value).
- `rizzdb-query` `sql::top_k_equals_the_head_of_the_sorted_rows` (extended to 5000 rows in
  several batches, limits up to 4999): rows that tie with the bound, rows beyond it, NULLs.
  Mutation-checked: dropping the ties fails it.
- The scans' results with filters on cached and uncached chunks: the existing differentials
  (`RIZZDB_STORAGE=column`, default and tiny caches) and
  `a_scan_of_columns_small_against_the_cache_leaves_its_chunks`.

## Outcome

Delivered as specified. A sum without GROUP BY in four lanes was tried and dropped (no
measurable change: the `i128` accumulation is not the bound).

Measured 2026-12-05 in the session container (4 cores, one thread a statement), the
comparison's dataset (1M rows, column-primary, 2 MiB row groups), `rizzdb-sqlbench` in
release, 2 warm-ups and 9 repeats, the median of a run, the lower of two interleaved runs;
before is ISS-0104's binary. Milliseconds:

| statement | before | after |
|---|---|---|
| sum of one column | 3.05 | 2.28 |
| sum of two columns and the maximum of a third | 9.21 | 5.75 |
| filter keeping 10 %, a count and a sum | 5.11 | 3.90 |
| filter keeping 50 % | 8.31 | 6.37 |
| two predicates, a count | 13.26 | 6.56 |
| GROUP BY 10 integers | 5.62 | 4.15 |
| GROUP BY 5 texts | 8.91 | 9.00 |
| GROUP BY 1000 texts | 6.51 | 7.21 (second run 9.94 → 7.96: within its noise) |
| GROUP BY 100k integers, first 10 | 53.05 | 47.59 |
| first 10 by a column | 7.03 | 4.87 |
| join to 1000 rows | 12.54 | 11.01 |
| join to 100k rows | 35.72 | 33.25 |

The same statements on the row-primary database are unchanged (within 2 %; they do not take
these paths). Left in the scan: the per-slice lists (ISS-0116).

**Gates:** pre-push checks (fmt, both clippy runs, `check-disallowed`, `records.py check`,
`nextest --profile ci`: 1420 passed). Full checks: `nextest --workspace` (1633 passed); doc
tests; the differentials in release (129 passed); clippy in release; rustdoc with all
features; `RIZZDB_STORAGE=column` (1633 passed); `RIZZDB_LSM_TINY=1` (1632 passed, the one
failure is `compact_table_rewrites_flushed_runs_into_larger_row_groups`, known as
ISS-0080). Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc
without features, shellcheck.
