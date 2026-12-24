# P1 review brief

For the joint review of P1 (the user delegated P1 through implementation on 2026-11-02, and the
rest of P1 with decisions by agent judgment on 2026-11-13). This brief says what P1 delivered,
where the exit criteria were narrowed or amended, which decisions need the user's view, and
what is left for P2. Evidence: [P1 findings](experiments/p1-findings.md) and the phase results
it links; every decision taken by agent judgment is in the
[decision appendix](p1-review-decisions.md) (Phases 8–16) and the
[decision log](p1-decision-log.md) (rows 1–27, from 2026-11-13).

## What P1 delivered

- **One authority interface, three storages** (Phases 8, 13b, 15): the reference
  (full-state) authority, the LSM row store, and column-primary tables (an LSM whose row-tree
  runs store column-format blocks); databases mix them; the storage is chosen at creation.
- **Durability v2** (Phases 9, 13a): WAL format 2, manifest v2 with components, recovery v2
  with crash-at-every-operation coverage; the real file system adapter.
- **Locks and horizons** (Phase 10): two horizons, transaction kinds, a pin policy,
  incremental GC, the lock-hold invariant enforced in CI (work bound).
- **Synchronous maintenance** (Phase 11): projections and indexes maintained in the commit
  section on non-blocking structures; fresh snapshots covered.
- **Columnar results** (Phase 12) and **columnar scans of column tables** with zone maps
  (Phase 15): aggregates at 0.12–0.26 of the row path, 0.33 of the bytes.
- **Persisted representations** (Phase 14): recovery loads projections and indexes (ratio
  0.03–0.05 against a rebuild).
- **Schema evolution** (Phase 16): `ADD COLUMN` with a default, `RENAME`, `DROP COLUMN` on every
  storage, with data removal by compaction.
- **Larger than memory** (Phases 13b–15): 4× the memory budget on a real file system for LSM
  (with representations) and column tables.

## P1 exit criteria

All eight are met or met with a narrowing; one (5) has an open dependence. The table is in the
[findings](experiments/p1-findings.md#p1-exit-criteria).

## Narrowed or amended criteria (decide whether to accept)

1. **Criterion 2 — representations resident.** Projections and indexes are O(rows) in memory,
   outside `memory_budget`; paging moved to P2 (decision log row 15; Phase 14 decision 2). The
   Phase 14 4× run used a narrow projection and a low-cardinality index with a `budget +
   96 MiB` ceiling (Phase 14 decision 12).
2. **Criterion 3 — coverage after a disconnect.** Guaranteed while `Attached`; after a
   panic-driven disconnect, forced queries wait 100 ms and return `NotCovered` (Phase 11, ADR
   0016 amendment 8).
3. **Criterion 5 — write amplification.** Judged on a 600-s window, debt-inclusive, three
   start points (Phase 13b); met at the L1 rate (4.6–6.0×) and at 2 M rows (9.4×), **not** at
   100 commits/s (58.4×). P1 leaves the rate dependence open.
4. **Criterion 4 — group commit.** Undecided: this VM's device is not decision-grade, so group
   commit stays off against the literal rule (Phase 10, flagged). Needs a measurement on the
   user's host.
5. **Phase 15 — 15a/15b merged** by building column-primary tables inside the LSM (decision log
   row 10): the plan's separate segment-based column store (persisted segments, generations,
   delete bitmaps) was not built.
6. **Phase 16 — no `DROP PROJECTION` / `DROP INDEX`** (row 22): a referenced column cannot be
   dropped; no compaction trigger for dropped data (row 23); the crash loop has no DDL steps
   (row 26).
7. **No conversion between storages** (Phase 13b, flagged): a full-state table stays on the
   reference authority.

## Decisions to review first

The [appendix](p1-review-decisions.md) marks **[FLAGGED]** and **[CRITERION]** items; the most
consequential:

- Column-primary tables as LSM column-format runs (row 10) — the architecture of P1's second
  storage.
- Representations resident (criterion 2), and the move of paging to P2 (row 15).
- Group commit left off (Phase 10).
- The criterion-5 method and verdict (Phase 13b), with Phase 17's rate figure.
- V3: falsified at 0.97 % for lookups that fetch rows (8.6×; counts 47×); the Phase 12 review
  had already flagged the `to_rows()` reading.
- Specs approved by agent judgment after agent review rounds (rows 14, 24, 27), and the
  amendment of Phase 16's exit 6 (row 26).
- Process: work was pushed to the session branch `claude/upbeat-dirac-cgyjv0` (row 1) until the
  user restated mainline development on 2026-11-14; it is now on `main`.

## Risks and known gaps

- Representation memory (V4: 145 B/row for a three-column projection, 3× P0) and its
  residency.
- LSM read latency 2.6–6.1× the in-memory reference (warm), up to 21× cold.
- Low-rate write amplification; the key tree's ≈ 50 % share of run bytes.
- Measurements ran on a 4-core cloud VM with `SimVfs` (fsync and I/O as memory copies)
  except the 4× runs (real file system on the VM's overlay disk).
- Unmeasured since 13b: `Commit` maxima of 2–17 ms, the oversized reopen, RSS above the heap.

## P2 candidates

Representation paging and a smaller writer footprint; `DROP PROJECTION` / `DROP INDEX`;
change-volume–driven checkpoints and representation rewrites; a key-tree run format (or merged
trees); lazy block decoding for LSM reads; a compaction trigger for dropped data and exact
`live_bytes`; storage conversion; group commit on decision-grade hardware; the V3 row-fetch
path; DDL in the crash loop.
