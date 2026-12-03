# P1 decisions taken by agent judgment (Phases 8–16)

Appendix to the [P1 review brief](p1-review-brief.md). Decisions from 2026-11-13 on are the
rows of the [decision log](p1-decision-log.md) (rows 1–27) and are listed here only where the
log does not hold them. **[FLAGGED]**: the docs put the decision to the joint review.
**[CRITERION]**: it narrows, amends or re-scopes a P1 or phase exit criterion. Sources are under
`docs/`; "OQ n" is a spec's open question n (decided before approval).

## Process

- The P1 plan was approved by agent judgment; P1 was delegated through implementation with a
  joint review at the end (`p1-plan.md`).

## Phase 8 — authority interface

- The recent-change table lands in Phase 8 with the single horizon (the columnar authority
  cannot answer `changed_after`) — `specs/phase-8` OQ 1.
- The columnar test authority is selected by test configuration, not a persisted option — OQ 2.
- Conflict-table prune budget `max(batch, 2 × writes)` — review section.
- [CRITERION] `lock_stats` defaults to off: its overhead (9.3 %) misses the < 3 % criterion —
  implementation notes, retro.

## Phase 9 — WAL format 2 and I/O

- Salts from `rand::random` (no `getrandom` dependency); payload `format_version` 2 with a
  `kind_version` byte; the process-kill test re-executes the test binary; format 2 has a header
  checksum and `StdVfs` is Unix-only — `specs/phase-9` OQ 1–4.
- `history_seeds` keeps `rand::random` under a local allow; torn-header areas of 16 / 28 bytes;
  CI crash-loop seed 11 → 19 — implementation notes 1, 2a.
- [CRITERION] Process kill requires 20/20 with a 120 s cap (spec: 30 s) — item 3, review row 3.

## Phase 10 — locks and horizons

- One `Txn` type with a runtime kind; expired pins excluded by a read guard (GC never waits for
  readers); revocation of the horizon holder (later: every read-only pin at the horizon); exact
  retained bytes; no chunked checkpoint format (bounded checkpoints to Phase 13);
  `MirroredDurable` kept as a test facade — `specs/phase-10` OQ 1–6.
- [CRITERION] Projection and index whole-structure operations exempt from the work bound until
  Phase 11, so their 1 ms hold target applies from Phase 11 — OQ 7; `p1-plan.md` criterion 4.
- Index prune by batch intersection; caller-driven GC; cancellable compactions instead of
  revocable maintenance pins; shadow validator and hard recovery failure (skipping deferred) —
  OQ 8, 9, 14, 15.
- [CRITERION] Group-commit decision rule (fsync share ≥ 50 % and target missed or < 2×
  headroom, device gate); "single-row commit latency" is the `commit()` call — OQ 10, 11, 16.
- No logging dependency; `Instant::now` only in measurement code — OQ 12, 13.
- Index-test coverage minimums lowered after the per-row prune; CI seed 19 → 22 with a byte
  comparison against the shadow validator; partial revocation accepted; a pump counts a large
  record as one item (split deferred) — code review notes.
- Lock-statistics overhead (7.9 %) not pursued; `lock_stats` stays off — item 9.
- **[FLAGGED][CRITERION] Group commit not decided, stays off**, overriding the numeric gate:
  the VM's device is not decision-grade; the measurement belongs on the user's host —
  `specs/phase-10` item 10, `experiments/phase-10-results.md`.

## Phase 11 — synchronous maintenance

- One writer under the commit mutex per synchronous representation; the writer seals tails;
  typed atomic slots (no `unsafe`); one root per touched representation per commit; compaction
  at `max(H, T0)`; delta prune as a rewrite generation; a 4 B/row latest-value table; in-house
  `PMap` and `PBitmap`; swaps through a synchronous follower; `panic = "unwind"` required
  (documented); GC runs index prunes and rewrites inline; cancellation as a flag; loom models in
  `rizzdb-txn` — `specs/phase-11` OQ 1–16, 18–20.
- [CRITERION] P1 exit criterion 3 narrowed: never `NotCovered` while `Attached` at or above
  the lower bound; after a disconnect, forced queries wait `reattach_wait` (100 ms) then return
  `NotCovered`; five failed rebuilds stop at `Failed` — OQ 17, ADR-0016 amendment 8.
- [CRITERION] `read_at` below `T0` may return `NotCovered` — review finding 11.
- [CRITERION] Forced registration and attach tails above N are accepted commit-section work —
  code review of items 6–7, finding 2.
- The maintenance mutex is held across catch-up rounds (a recorded deviation); `ValueCodes`
  never frees codes (known gap); RSS ≈ 1 GiB above the live heap left as a hypothesis —
  item 6 notes, `experiments/phase-11-results.md`.

## Phase 12 — columnar results

- `ResultBatch` type; `Vec<ResultBatch>` without a stream or batch-size guarantee; checked
  constructors; logical equality; borrowed row views; move-or-gather; typed ORDER BY slots;
  scans untouched (size S) — `specs/phase-12` OQ 1–13.
- [CRITERION] V3 method: same-session baseline, median of three alternating runs, ±10 % noise
  gate — OQ 14.
- **[FLAGGED] V3 confirmed at 13.5× but 7.4× with `to_rows()`**; the Phase 8–11 slowdown not
  bisected (later bisected and fixed after Phase 12) — item 4.

## Phase 13a — manifest v2 and recovery v2

- Phase 13 split into 13a and 13b; a 1 024-id lease; orphans deleted only at recovery;
  full-snapshot manifests; id-named files written in place; catalog history in the system
  file; carry-forward of unchanged components; derived entries `rebuild-required`; row rules
  validated at `ts − 1`; operator option `Fail` by default; streaming replay; forced re-persist
  on upgrade; checkpoint and manifest mutexes split; content equality instead of byte equality
  with P0 — `specs/phase-13a` OQ 1–18.
- A `push_history` deep copy in the commit section accepted (O(DDL records)) — review 5a.

## Phase 13b — LSM row store

- **[FLAGGED][CRITERION] No conversion between component kinds**: full-state tables stay on the
  reference authority, databases mix storages, LSM tables under `Reference` are `Unsupported`
  — `specs/phase-13b` decision 10.
- [CRITERION] Its 4× run covers LSM data without representations (Phase 14 repeats it with
  them) — `p1-plan.md`.
- New crate `rizzdb-lsm`; the memtables are the Phase 11 delta log and a key log; no
  compression; per-block CRCs; in-house XXH64, Bloom filter and cache; LevelDB-scaled levels;
  fallible reads; write stalls before the section with help and a timeout; a capped retained
  log; size and age flushes; one storage task per table plus a checkpoint task by WAL volume;
  `RowStorage::Lsm` the default; `CheckedVfs`; verification by recomputation in the 4× run —
  OQ 1–18.
- The lost-run window closed by three rules — "Open items carried from 13a".
- Rule A (a checkpoint does not force a small memtable's flush; the WAL keeps it to
  `checkpoint_wal_bytes / 2`) and rule B (no level-0 tombstone push-down under writes) — ADR
  0014 amendments 13, 14.
- [CRITERION] The criterion-5 fix belongs to 13b (work item 9), not Phase 17.
- **[FLAGGED][CRITERION] Criterion 5's window 60 s → 600 s, debt-inclusive, three runs at
  `--l0-phase` 1–3** (the 60-s command gives 17.6×) — item 9.
- **[FLAGGED][CRITERION] P1 exit criterion 5 judged met at the L1 workload's rate** (5.6–7.4×);
  rate (100 commits/s: 36.5×) and size (8.7× at 2 M rows) dependence left to Phase 17.
- A stalled helper may run an engine checkpoint inside `commit()` (at most once per `l0_stop`
  flushes) — ADR-0014 amendment 12.
- `RIZZDB_LSM_TINY` only in debug builds; a dead checkpoint task's work goes to the storage
  tasks; residual `Commit` maxima (2–17 ms) and an oversized reopen (160.6 MB above
  `budget + 64 MiB`) recorded as open findings.

## Phase 14 — persisted representations

- Representations persisted at the checkpoint timestamp from their covered root — decision 1.
- **[FLAGGED][CRITERION] Representations stay resident** (O(rows), outside `memory_budget`;
  paging moved to P2, decision log row 15) — decision 2.
- Index files hold the published root; the rewrite rule `max(cwb / 2, F)` with epochs;
  non-attached representations become `rebuild-required`; content failures rebuild; loaded
  representations attach without the handover; exact index replay; streaming builds; manifest
  kind 5 — decisions 3–11, 13.
- **[FLAGGED][CRITERION] The 4× run's shape** (projection `(k, ver)`, index on `ver`, ceiling
  `budget + 96 MiB`) — decision 12.
- [CRITERION] Recovery target "loaded ≤ 0.5 × rebuild" (loose: `SimVfs` I/O is free) —
  decision 14.
- Help checkpoints never write representation files; the checkpoint install is not split from
  representation writes; no checkpoint task without LSM tables; smaller review choices —
  review log.

## Phase 15 — column-primary tables

- Decision log rows 10–13 (including **[FLAGGED][CRITERION] column-format blocks inside the
  LSM**, which merged 15a and 15b) and 16–21.
- Not in the log: block bounds 1 024 entries / 16 KiB (decision 5); cached blocks fully checked
  at insert with lazy rows (decision 9); Int64 FOR over `v XOR 2^63`; the planner's
  `RowRange` and `TableColumns` rules; the overlay's own merge.

## Phase 16 — schema evolution

- Decision log rows 22–26 (including **[FLAGGED] no `DROP PROJECTION`/`DROP INDEX` in P1** and
  **[CRITERION] the crash loop without DDL steps**).
- Not in the log: evolution in `TableDef` with `ColumnDef` unchanged (decision 1); names unique
  among live slots, a dropped name reusable, the primary key renamable but not droppable
  (decision 4); constant defaults, a NOT NULL `ADD` needs one (decision 5); nulling at the
  version horizon, never in flushes (decision 6); a per-table shape version for
  `SchemaChanged` (decision 7); DDL requests a checkpoint and flushes stay uninstalled until it
  is durable (decision 10).
