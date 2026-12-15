---
id: ISS-steg
title: "Add repeatable scripts/bench-smoke.py with JSON baseline diff"
status: done
priority: P2
milestone: MS-0037
depends: []
created: 2026-12-14
closed: 2026-12-15
---

# ISS-steg — Add repeatable scripts/bench-smoke.py with JSON baseline diff

## Goal

Comparing release performance against a pre-milestone baseline during `MS-0029` required an ad-hoc
scratch script over `oltp-embedded`, `fts-probe`, `eshop-analytics`, and `rizzdb-sqlbench`, which
delayed catching the SQL fast-path regression fixed in `ISS-sxar` until milestone closeout. Add a
repeatable in-repo `scripts/bench-smoke.py` supporting `--save-baseline <path>` and
`--compare <path>` JSON diffs with `<= 10%` regression highlighting, checked by
`scripts/check-scripts.py`.

The suites themselves belong in the repository (from the MS-0032 suggestion triage): every A/B
of MS-0032 recreated the `rizzdb-sqlbench` schema, data generator and plans by hand, including
a JSON + full-text dataset (`attrs JSON` with a bitmap index, `FULLTEXT (title)`) that no
tracked plan has. When this closes, they live under `crates/rizzdb-bench/` and
`bench-smoke.py` runs them; a DML plan runs on a fresh copy of the database (`--copy-dir` or
equivalent) so repeats do not mutate shared state; and `rizzdb-sqlbench` returns the rows of
`EXPLAIN` / `EXPLAIN ANALYZE` so a plan choice can be scripted.

## Behavior

- `scripts/bench-smoke.py` runs the protocol's release suites, `--rounds` times each (default 3),
  and takes the median per metric (lower is better):
  - `oltp-embedded --json`: mean microseconds per operation of each step;
  - `fts-probe --json` (new): each query's p50 and the milliseconds per updated document;
  - `eshop-analytics --json` (new): Q1–Q3 warm median;
  - `rizzdb-sqlbench` over the checked-in `items` suite (`crates/rizzdb-bench/suites/items/`:
    `schema.sql`, `after.sql` with the `(cat, price)`, `FULLTEXT (title)` and JSON
    `BITMAP (attrs)` indexes, `read.json` with the MS-0029 query names plus `explain_*`
    queries, and `dml.json`). The script generates the 50,000 rows deterministically, loads
    them once, runs `read.json` on the loaded database and `dml.json` on a fresh copy of it each
    round.
- A comparison fails (exit 1) on a metric more than `--threshold` percent (default 10) slower,
  a changed `explain_*` plan (the lines before the first blank one, so `EXPLAIN ANALYZE`
  timings are ignored), or a changed digest of a query's rows. Two ways:
  - `--baseline-bin-dir B --bin-dir C` runs both builds in one invocation with their rounds
    interleaved;
  - `--save-baseline PATH` and, later, `--compare PATH`.
- `--scale quick` runs the suites at small sizes in seconds; `--suites` picks a subset;
  without `--bin-dir` the script builds the release binaries.
- `rizzdb-sqlbench`: a load column type `j` (JSON), and an `EXPLAIN` / `EXPLAIN ANALYZE`
  statement returns one text row per plan line.

## Tests

- `scripts/tests/bench_smoke_test.py`: deterministic, typed `items` rows; the suite files parse
  and every DML run uses a statement of its own; output parsing per suite; medians, plans
  (`ANALYZE` tail cut), row digests and a failed query in `sql_metrics`; regression, plan and
  row changes in `compare`.
- `rizzdb-sqlbench` unit tests: `explain_returns_its_plan_lines_as_rows`, and the `j` field
  type in `fields_and_options`.

## Outcome

`scripts/bench-smoke.py` reproduces the MS-0032 performance protocol from the repository alone:
the four suites with the MS-0029 arguments, and the `items` dataset, schema, indexes and plans
that every MS-0032 A/B recreated by hand are now `crates/rizzdb-bench/suites/items/` and a
deterministic generator. At full scale, one round of all four suites takes about 5 s on the
4-vCPU devbox (the `items` load included). The `explain_*` queries pin the plans:
`RowPointLookup`, `OrderedIndexIn idx_items_cat_price` and `JsonBitmapScan idx_items_attrs`.

First A/B, `sql` suite, MS-0032's closing commit `d0e84d44` (with this `rizzdb-sqlbench`) against
`HEAD`: no plan or row change. On wall-clock time the devbox is too noisy for a 10% gate. Whole
runs minutes apart differ by up to 2× for the same binary, and even 5 interleaved rounds flagged
+16% to +37% on four queries while DML came out 25% faster. Callgrind instructions per query
(203 runs, empty plan subtracted) settle it:

| Query | Instructions vs `d0e84d44` |
|---|---|
| `sql_pk_range_100` | +3.1% (the row cursor's 4-row first batch, ADR-0067) |
| `sql_pk_range_5000_rows` | −0.4% |
| `sql_pk_point` | 0.0% |
| `sql_json_attr_filter` | 0.0% |
| `sql_ix_in_rows` | −0.9% |

`--baseline-bin-dir` interleaves the two builds' rounds for this reason. `sql_json_agg`
(~60 ms on both commits, against MS-0029's 4.2 ms on its hand-made data) is the dataset's JSON
shape (`attrs->>'brand'` extracted from every row, `scan` 56 ms of 59), not a change.

Found on the way: plain `EXPLAIN` rejects a scalar-function `WHERE` and an expression
`GROUP BY` that execute (filed as ISS-33jz, P2); `explain_json_attr_filter` uses
`EXPLAIN ANALYZE` until then.
