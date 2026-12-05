---
id: ISS-0086
title: "A scan of a row-primary table decodes only the columns it reads"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0086 — A scan of a row-primary table decodes only the columns it reads

## Goal

- A scan of a row-primary table (the default storage) decodes each full row into values and
  builds the batch from them: every scan query of the [engine comparison](../experiments/engine-comparison.md) takes 2.5–3.3 s for 1M rows of
  16 columns whatever it reads (about 2.6 µs a row), 100–1000 times the column-primary table
  and 3–80 times SQLite, which is also a row store and decodes only the columns a statement
  reads (`refs/sqlite/src/vdbeaux.c`, `sqlite3VdbeSerialGet`). The process peaks at 230 MiB
  against 43 MiB.
- The class: any aggregate, filter or join over a row-primary table that no index answers.
- When closed: a row scan decodes only the projected columns of each row and tests pushed
  predicates before it builds values (the row format gives a column's position without
  decoding the columns before it, or the issue records why it cannot and what changes);
  tests on tables of few and many columns, with nulls and with text of every length; the
  comparison's scan class measured before and after.
- Related decision, the user's: which storage a table gets by default (ADR-0015); see gap 1
  of the comparison.

## Behavior

- A full scan of a row-primary LSM table is planned as the table-columns scan
  (`Scan::TableColumns`), as a column-primary table's is: the storage reads the stored
  rows through its columnar cursor, which decodes only the columns the statement reads,
  tests pushed ranges before it builds values, and hands batches of columns over. The
  executor's row scan (`Scan::RowFull`) stays for the reference storage.
- A batch stream returns its first batches early: the first is returned once it holds 64
  rows, each next one at four times as many, up to `stream_batch_rows`. A statement that
  needs few rows (`LIMIT`, `EXISTS`) over a filter few rows pass no longer waits for a
  full batch of passing rows; this holds for both storages.
- Results do not change; `EXPLAIN` of a row-primary table's full scan shows the
  table-columns scan with its pushdown.
- Not in this issue: a row format with column offsets (a column is reached by walking
  the values before it), the eager decode of row blocks into the cache.

## Tests

- The existing differentials and the storage matrix (default row-primary, `RIZZDB_STORAGE=
  column`, `RIZZDB_LSM_TINY=1`) run every query on the new plan; plan goldens for a
  row-primary full scan with one and two pushed columns and a residual.
- The stream: batch sizes grow 64, 256, 1 024, ... to the limit; a filtered stream's first
  batch is returned after the chunks that give 64 rows, not 8 192; rows and order equal
  the whole scan's.
- The comparison's scan class on the row-primary table before and after, with peak memory,
  and `LIMIT 10` over a filter on both storages.

## Outcome

Delivered as specified; the row format gives no column position without passing the
columns before it, so the issue records what remains (ISS-0102). Three changes:

- The planner's full scan of a row-primary LSM table is the table-columns scan, whose
  cursor over stored rows already decoded only the read columns and tested pushed ranges;
  a key range of such a table stays the alternative it was. The bitmap and ordered-index
  cost rules take the table's storage, not the alternative scan's kind, so their choices
  are the ones before (their constants are due for a new measurement, ISS-0103).
- The projected decode of a stored row passes the columns before the last one read by
  their lengths and does not read the ones after it (the block's decode has walked the
  row).
- A batch stream hands its first batch over at 64 rows and each next one at four times as
  many: found when the new plan made `LIMIT 10` over a filter slower, because a stream
  collected 8 192 passing rows first. It holds for column-primary tables too.

Measurements (the session, in memory, the comparison's 1M-row `facts` of 16 columns,
row-primary, medians, ms; before: the comparison's first results, 2.5–3.3 s for every
scan statement, and 1 955–2 132 measured here on commit d0fab82 under a running test
suite):

| statement | before | after | SQLite | DuckDB |
|---|---|---|---|---|
| sum of one column | ~2 500 | 539 | 30 | 1.5 |
| filter 10 % | ~2 500 | 540 | 140 | 2.9 |
| filter 50 % | ~2 500 | 587 | 753 | 3.1 |
| `LIKE` on a long text | ~2 500 | 722 | 81 | 35 |
| group by 1000 texts | ~2 500 | 1 013 | 419 | 6.5 |
| group by two keys | ~3 000 | 893 | 2 055 | 11.7 |
| join to 1000 rows, group | ~3 000 | 656 | 1 664 | 8.6 |
| `SELECT * ... WHERE qty = 3 LIMIT 10` | 6.2 | 1.9 | | |
| the same on the column-primary table | 13 | 0.5 | | |

Peak memory of the scan class: 186 MiB (before 230; SQLite 26, DuckDB 110).

Left: about 540 ms of every scan is the load, checksum and walk of every block and the
cursor's vector per row (ISS-0102); the cost model's constants (ISS-0103).

Gates: `cargo fmt --all --check`, both clippy runs, release clippy, `cargo xtask
check-disallowed`, `scripts/records.py check`; `cargo nextest run --workspace` 1604 of 1605
passed; doc tests; release differentials 126 passed; rustdoc with all features;
`RIZZDB_STORAGE=column` 1604 of 1605; `RIZZDB_LSM_TINY=1` 1603 of 1605 with the known
failure of ISS-0080. The one failure in all three runs was
`measurement_runs_complete_at_small_scale`, which counted three moved columns for a result
that now comes in two batches; its assertion now counts three a batch, and the test passes
under the three settings (run alone; the whole suites were not run again after this
test-only change). Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`,
rustdoc without features.
