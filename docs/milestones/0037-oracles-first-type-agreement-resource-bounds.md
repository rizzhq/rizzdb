---
id: MS-0037
title: "Oracles first: type agreement, resource bounds, benchmark baseline, deterministic executor"
status: done
created: 2026-12-15
closed: 2026-12-15
---

# MS-0037 — Oracles first: type agreement, resource bounds, benchmark baseline, deterministic executor

## Goal

Build the oracles that gate the rewrite before the rewrite starts, so the exit criterion of
the following milestones is a machine check instead of a blind audit with a zero-finding target
([target architecture](../target-architecture.md) section 7).

- Type and value agreement at the result boundary (`ISS-jazp`).
- Resource oracle: generated SQL under a hard allocator cap and a deadline (`ISS-vtqh`).
- Repeatable benchmark script with a baseline diff (`ISS-steg`).
- Seeded deterministic executor for engine concurrency (`ISS-z1aa`).

## Exit criteria

1. All four issues `done`.
2. Both new oracles run in `nightly.yml`, and each finds, on the commit before its fix, at least
   one representative of the defect classes of the `MS-0028` to `MS-0032` audits it targets
   (type and value: `ISS-8jzr`, `ISS-a7xc`; resources: `ISS-05x7`, `ISS-f2v5`, `ISS-pn1d`).
3. Every finding of the oracles on the current engine is fixed or filed.
4. `scripts/bench-smoke.py` reproduces the `MS-0032` performance protocol from the repository
   alone.

## Protocol

Criterion 2 is measured by running each oracle on the parent commit of the named fix and on the
fix itself. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: the four issues, `nightly.yml` wiring, `docs/testing.md`. Out: the rest of `MS-0033`
(whole-engine simulator, stateful tests, continuous fuzzing, real-filesystem crashes), which
follows the restructuring.

## Outcome

Closing commit: `3371197` (code). Full `nightly.yml` on it: green, all 10 jobs (run `49574621886`; the resource oracle took 63 s in `full`).

1. **All issues done — MET.** 5/5 issues `done`: the four planned (`ISS-z1aa`, `ISS-jazp`,
   `ISS-vtqh`, `ISS-steg`) and `ISS-wvtt` (push CI type-checks the loom and shuttle builds and runs
   a PostgreSQL 19 and ORM compat smoke), added from the MS-0032 retrospective. ADRs: `ADR-0084`
   (type and value agreement oracle), `ADR-0085` (resource oracle); amended `ADR-0011`
   (deterministic executor), `ADR-0026` and `ADR-0062` (decimal and branch types), `ADR-0028`
   (allocator cap), `ADR-0067` (byte-bounded first batches and column slices).
2. **Both oracles run in `nightly.yml` and find their defect classes on the parent commits —
   MET.** The type oracle runs under every SQL test, SLT, differential and fuzz run (the nightly
   workspace run and `differentials`); the resource oracle runs in the nightly workspace run (its
   own binary, alone). Measured by the protocol, on each fix's parent and on the fix:
   - Type and value, with the oracle ported onto each commit:
     - `ISS-8jzr`: on the parent `9afae87`, 9 `rizzdb-query` tests disagree, e.g.
       `SELECT 1.25 * 2.40` (described scale 2, returned 4). On the fix `2be412a`, 3 of them
       pass. The 6 left disagree on `AVG` scales, `::numeric` and typed branches, which
       `ISS-jazp` fixed.
     - `ISS-a7xc`: on the parent `57f4614`, each statement of its regression test disagrees
       (`coalesce('2', 1)`: described `Int64`, returned `Text`). On the fix `b51d1f8`, none
       of them does. The Int64/Text cases left are typed branches with no common type
       (`1.5::float8` versus `UPPER('42')`), which `ISS-jazp` fixed.
   - Resources, `RIZZDB_SEED=2`:

     | Commit | `ISS-pn1d` (derived tables) | `ISS-f2v5` (conjunctions) | `ISS-05x7` (wide rows) |
     |---|---|---|---|
     | `cd689c3`, parent of the `ISS-pn1d` fix | stack overflow, 2^30 nodes past the cap | stack overflows | cap overruns |
     | `1ee8210`, the `ISS-pn1d` fix (parent of the `ISS-f2v5` fix) | none | stack overflows | cap overruns |
     | `9afae87`, the `ISS-f2v5` fix | none | none | 24 cap overruns |
     | `c9c654b`, parent of the `ISS-05x7` fix `112a1e6` | none | none | cap overruns |
     | `112a1e6`, the `ISS-05x7` fix | none | none | 20 cap overruns |

     The ISS-05x7 fix itself still fails 20 wide-row cases, so it was incomplete. They are the
     two reads `ISS-vtqh` bounded: a row cursor's 256-row first batch, and column group slices
     not counted in the chunk's bytes.
3. **Every oracle finding on the current engine is fixed or filed — MET.** The type oracle
   found six disagreements on the engine at activation, all fixed in `ISS-jazp`:
   - `AVG(Decimal)` scale;
   - bare `::numeric`;
   - decimal `CASE`/`COALESCE` branch scales;
   - quotient scales;
   - typed branches with no common type;
   - `NULLIF` with an untyped literal.

   The resource oracle found the two wide-row reads above, both fixed in `ISS-vtqh` (112 MB to
   8.4 MB and 105 MB to 9 MB under an 8 MiB pool). After the fixes, twelve random seeds of 400
   cases are clean. Not an oracle finding, but found while building the benchmark suite: plain
   `EXPLAIN` rejects some statements that execute, filed as `ISS-33jz` (P2).
4. **`scripts/bench-smoke.py` reproduces the MS-0032 performance protocol from the repository
   alone — MET.** It runs:
   - the four suites, with the MS-0029 arguments;
   - the `rizzdb-sqlbench` `items` suite (schema, indexes, plans and data generator) checked
     into `crates/rizzdb-bench/suites/items/`, with DML on a fresh copy of the database each
     round.

   It takes the median per metric and fails on a regression over 10%, a changed plan or changed
   rows, with the builds' rounds interleaved (`--baseline-bin-dir`) or a saved JSON baseline.
   One round of all four suites at full scale takes about 5 s. The generated `items` data is
   not MS-0029's hand-made data, which was never committed, so absolute figures differ from
   earlier milestones: `sql_json_agg` is about 60 ms here against 4.2 ms there, the same on the
   MS-0032 closing commit. On this cloud devbox, wall-clock time alone cannot decide a 10%
   question for sub-millisecond queries: the first A/B against `d0e84d44` flagged +16% to +48%
   on five queries. Callgrind showed −0.9% to +3.1% instructions, and the process rule now
   says to confirm a flagged sub-millisecond query that way.

## Retrospective

- **What worked:** each oracle was proven against the real defects it targets, by running it
  on the commits before and after their fixes. Both oracles also found real defects in the
  current engine on their first runs: six type disagreements and two unbounded wide-row reads.
  Running each statement in a child process under a hard allocator cap made crashes and
  overruns countable findings with one-line reproductions. Callgrind again settled a noisy
  A/B.
- **Friction and lessons:**
  - Porting an oracle onto old commits was manual every time: a saved diff, copied files, a
    worktree with its own target directory, conflicts on fix commits. One parent-commit run
    was also invalidated by changing the shared worktree while it built.
  - The first version of a column-scan fix passed pre-push and broke six release-differential
    tests.
  - Wall-clock A/B on the devbox varies by up to 2× between runs.
  - The ISS-jazp Outcome cited parent commits in a way that read as the fix commits.

  All of these are logged as suggestions.
- **DX/CI/monolith/ADR check:**
  - Push CI gained the loom and shuttle type-checks, the bench bin tests and a 15 s compat
    smoke in parallel jobs, so the `fast` budget holds.
  - Two ADRs were added and five amended.
  - No production code moved between crates. The engine changes are local:
    - decimal and branch typing in `rizzdb-sql` and `rizzdb-query`;
    - the row cursor's first batch in `rizzdb-txn`;
    - column group slices in `rizzdb-lsm`.
- **Recommendation:** `MS-0038` (one query engine) next, as planned. Its exit criteria can now
  be the type oracle, the resource oracle and `bench-smoke.py` against the MS-0037 closing
  commit. First, one hygiene issue: a script that runs an oracle on a given commit, so
  "found on the parent, gone on the fix" is a one-line check for the rewrite's own fixes.
