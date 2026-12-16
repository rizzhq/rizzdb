---
id: ISS-k5hy
title: "New engine: statements allocate past the resource oracle's memory cap"
status: done
priority: P0
milestone: MS-0038
depends: []
created: 2026-12-16
closed: 2026-12-16
---

# ISS-k5hy — New engine: statements allocate past the resource oracle's memory cap

## Goal

The resource oracle of MS-0037 (`crates/rizzdb-bench/tests/resource`, nightly `full`) fails
with 96 findings: statements on the new engine allocate past the oracle's 48 MiB heap cap
instead of failing with `MemoryBudgetExceeded`. It has failed in every nightly since the new
engine took subqueries, set operations and CTEs (first red at `2ecfb4d`); the failures went
unnoticed because no session watched `nightly.yml`.

Shapes in the findings (seed `6261427187290780680`):

- wide rows under a scan with a `LIKE` filter, `max`/`min` over wide text, `GROUP BY` of wide
  text (`SELECT id FROM fat WHERE id > 6 AND v LIKE '%z%'`);
- cross joins, with and without a sort under a limit (`SELECT count(*) FROM t a, t b, t c`,
  `SELECT a.s, b.s FROM t a, t b ORDER BY a.s, b.s DESC LIMIT 1`);
- `string_agg` over a large generated input.

Reproduce one case: `RIZZDB_SEED=6261427187290780680 RIZZDB_RESOURCE_CASE=1 cargo nextest run
--cargo-profile release-checked -p rizzdb-bench --test resource`.

Done when the oracle passes on every seed it runs, each statement either finishing under the
cap or failing with the memory error, and the operators that held unreserved memory reserve
it before allocating (ADR-0080).

## Outcome

Three operators held memory they had not reserved; each now stays bounded or reserves before
it keeps rows:

- **Joins stream.** A join ran a whole probe batch through every step before handing out a
  row, so a cross join's fan-out piled up (`SELECT count(*) FROM t a, t b, t c` added 971 MiB
  before its timeout). The probe now yields one chunk of about 4,096 pairs at a time, and each
  step joins the deepest pending chunk first, so a join holds one chunk a step besides its
  hashed sides (0.5 MiB for the same statement; the sort over a cross join went 69 → 3.5 MiB).
- **Primary-key ranges size their chunks by row width.** The first chunk asked for 256 rows
  before their width was known: 256 MiB of 1 MiB rows. It now reads 4 rows, then sizes the
  next chunks to about 256 KiB as before (`WHERE id > 6 AND v LIKE '%z%'` over 1 MiB rows:
  97 → 10 MiB). A narrow range costs one more storage seek.
- **DML targets reserve as they read.** `DELETE`/`UPDATE` collected every target batch before
  reserving any; each batch is now reserved when kept, so `DELETE FROM fat RETURNING id` fails
  with `MemoryBudgetExceeded` at the pool instead of passing the cap.

Verification: the resource oracle passes on its default seeds, on seed `6261427187290780680`
(96 findings before) and on the three seeds of the red nightly at `adb9285` (95–96 findings
each, across storage kinds). Pre-push 12/12, release differentials 314/314.

Exit criteria:

- Oracle passes on every seed it runs, each statement under the cap or failing with the
  memory error: MET (five seeds above).
- Operators that held unreserved memory reserve before allocating (ADR-0080): MET for the
  three found (join output, key-order chunk, DML targets). `DELETE ... RETURNING` still reads
  whole rows when it returns only some columns; that is a cost, not a bound violation.
