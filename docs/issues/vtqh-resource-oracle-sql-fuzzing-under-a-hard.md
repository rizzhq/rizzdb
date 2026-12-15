---
id: ISS-vtqh
title: "Resource oracle: SQL fuzzing under a hard allocator cap and deadline"
status: done
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-15
adrs: [ADR-0085, ADR-0028, ADR-0067]
closed: 2026-12-15
---

# ISS-vtqh — Resource oracle: SQL fuzzing under a hard allocator cap and deadline

## Goal

Memory and cancellation bounds are checked by hand-written cases, and audits keep finding statements that exceed them. Add a fuzz oracle that runs generated statements (wide rows, deep and wide expressions, large inputs) against a server with a hard allocator cap at a fixed multiple of the query budget and a deadline; a crash, a cap overrun or a cancel later than the bound is a finding with a one-line reproduction.

## Behavior

- `crates/rizzdb-bench/tests/resource/` runs six pinned reproducers and 400 generated statements
  per seed (four seeds; row storage for even seeds, column storage for odd ones) against a
  database with an 8 MiB query pool and a 1 s statement timeout, each statement on a 2 MiB stack
  under a hard allocator cap of the heap at its start plus 6× the pool (ADR-0085).
- A crash, an allocation past the cap or a statement that ends more than 2 s after its timeout
  is a finding, printed with its SQL and `RIZZDB_SEED=… RIZZDB_RESOURCE_CASE=… cargo nextest run
  --cargo-profile release-checked -p rizzdb-bench --test resource`.
- `CountingAlloc` has an optional hard cap (ADR-0028 amended).

## Tests

- `peak::tests::a_cap_fails_the_first_allocation_past_it_then_lifts`.
- `read_bounds::wide_row_streams_hand_over_byte_bounded_batches` also reads a key range through
  a row cursor (fails without the fix: the first batch held 24 rows of 1 MiB).
- The oracle itself, in the default profile (`nightly.yml`).

## Outcome

The resource oracle runs pinned reproducers of the known defect classes and generated statements
(wide rows and their DML, long `AND`/`OR` chains on every plan shape, nested derived tables, deep
and wide expressions, inputs and results far larger than the pool), each in a child process so
that a crash is a finding rather than the end of the run. The statements run through the
embedded `Database` facade with the server's bounds (the query pool and the statement timeout
the server applies, the stack of a server connection's thread), not over the wire: the counting
allocator is exact per statement where a server's RSS is not (ADR-0085, alternatives).

On the parent commits of the fixes it was added to catch, with `RIZZDB_SEED=2`:

| Parent of | ISS-05x7 (wide rows) | ISS-f2v5 (conjunctions) | ISS-pn1d (derived tables) |
|---|---|---|---|
| `1ee8210` (ISS-pn1d) | cap overruns (pinned cases 1, 2) | stack overflows (`GROUP BY` shape) | stack overflow (case 4), 2^30 nodes past the cap (case 5) |
| `9afae87` (ISS-f2v5) | cap overruns | stack overflows | none |
| `112a1e6` (ISS-05x7) | cap overruns | none | none |

On the current engine it found two wide-row reads outside the pool, both fixed here (ADR-0067
amended):

- A row cursor's first batch took 256 rows before their width was known: `SELECT id FROM fat
  WHERE id > 6 AND v LIKE '%z%'` over 1 MiB rows held 112 MB under an 8 MiB pool; now 8.4 MB.
- A column group's slice was sized by rows and not counted in the chunk's bytes:
  `SELECT count(*), sum(length(v)) FROM fat` on column storage held 105 MB; now 9 MB. A group
  whose output fits the chunk is sliced exactly as before (a first attempt that always sliced a
  few rows first broke six column-scan tests that pin the fast paths' slices; the release
  differentials caught it).

After the fixes, twelve random seeds of 400 cases each pass; per class, the most heap a
statement added was about 34 MB (range DML on row storage, bounded: it does not grow with the
rows touched), 22 MB (wide-row reads), 22 MB (deep expressions), 17 MB (large inputs), 12 MB
(conjunctions) and 5 MB (derived tables). A run takes about a minute and runs alone in the
nightly suite.
