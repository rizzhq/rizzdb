# P0 review brief

Input for the joint human review at the end of prototype P0 (2026-11-01). Phases 2–7 were
specified, reviewed and approved by agent judgment, under the user's standing instruction to
finish P0 autonomously and stop only for a major blocker. This page lists what to look at; the
details live in the specs, ADRs and experiment documents it links.

## Outcome

- Phases 0–7 implemented; every work item reviewed by an agent code review, findings resolved
  in each spec's review log.
- Phase 7 exit criteria: see [phase-7-results.md](experiments/phase-7-results.md) and
  [phase-7-findings.md](experiments/phase-7-findings.md).
- Correctness: one hour at 1M rows with 0 divergences (17 719 checked results); a 10-minute run
  adds the automatic path, 0 divergences; crash loop 20 / 20.
- Value hypotheses (after the Phase 7c re-run): **V1 confirmed** (column path 7.8× / 6.6× /
  5.6× the row path at 0 / 1 / 5 % delta), **V2 confirmed** (p99 lag 6.6 / 4.6 ms at 10 000
  rows/s; 122–146 ms with compaction, reported only), **V3 falsified narrowly** (lookup 8.2×
  at 0.97 %, 12× at 0.5 %, 55× at 0.1 %; counts 51–214×), **V4 confirmed** (1.07× memory).
  History: Phase 7 had V1 at 0.61–0.67× and V3 apparently confirmed against a slow column
  path; Phase 7b fixed the column path (V1 4.6× at 5 %, V3 1.4×); Phase 7c made the delta
  columnar and index answers exact.
- [Phase 7b](phases/phase-7b-column-execution.md) and
  [Phase 7c](phases/phase-7c-columnar-delta-and-exact-index.md), added at the review's request:
  the column path executes on encoded segments; the delta store is columnar; the index keeps
  a dirty set and answers clean candidates without the row store (ADR-0008 amended).
  10-minute correctness re-runs with 0 divergences after each.

## Phases

| Phase | Spec reviews (findings) | Code review findings | Key result |
| --- | --- | --- | --- |
| [0 Foundations](phases/phase-0-foundations.md) | 2 rounds (29) | 14 | Workspace, types, reference MVCC model with random histories |
| [1 Log and recovery](phases/phase-1-log-and-recovery.md) | 2 rounds (25) | 15 | Logical WAL, checkpoints, manifest, `SimVfs` crash harness |
| [2 MVCC transactions](phases/phase-2-mvcc-transactions.md) | 1 round (12) | 10 | SI with first-committer-wins, registry, GC, loom models |
| [3 Row representation](phases/phase-3-row-representation.md) | 1 round (10) | 8 | Range scans, historical reads, `Representation` trait |
| [4 Column representation](phases/phase-4-column-representation.md) | 2 rounds (33) | 12 | Segments, delta merge, two-step compaction, executor |
| [5 Bitmap index](phases/phase-5-bitmap-index.md) | 1 round (12) | 10 | Roaring candidate superset with recheck, decoupled pruning |
| [6 Query core](phases/phase-6-query-core.md) | 1 round (15) | 7 | Logical query, rule-based planner, typed kernels, differential test |
| [7 Experiment](phases/phase-7-experiment.md) | 1 round (17) | 14 | 1M-row workload, shadow oracle, crash loop, V1–V4 |
| [7b Column execution](phases/phase-7b-column-execution.md) | 1 round (14) | 9 | Typed block decode, `Dict` batches, one-pass merge; V1 12 → 7.6×, V3 flips |
| [7c Columnar delta, exact index](phases/phase-7c-columnar-delta-and-exact-index.md) | 1 round (7, one high) | 9 | Typed delta, dirty set, index scans from projections; V1 confirmed, V3 8.2× at 1 % |

## Decisions taken by agent judgment

Each is recorded in the spec's "Open questions" section; the ones most worth a second look:

1. **Durable mirror** (Phase 2): `DurableState` keeps a second copy of the latest rows as the
   checkpoint source. Simple and safe; doubles latest-state memory (visible in V4's row-store
   figure).
2. **Primary-key index moved to Phase 2** (needed by SI key conflicts).
3. **`Executor` trait deferred to Phase 4**; harness threads allowed outside engine code (ADR
   0011 amendment).
4. **One maintenance entry point** for all representations (Phase 4); segment build is one step
   for the initial build, two steps for compaction. Phase 7 shows its cost: a compaction stalls
   the index pump ([F4](experiments/phase-7-findings.md#f4-one-maintenance-round-serializes-representations)).
5. **Bitmaps keyed by `RowId.sequence`**, partition 0 only; `drop_index` and nullable index
   columns out of P0 (Phase 5).
6. **No plan-time coverage check**; forced paths return `NotCovered`, automatic selection falls
   back to the row path (Phase 6).
7. **Shadow oracle instead of the full model** at 1M rows, one-hour run instead of multi-hour,
   `SimVfs` only (Phase 7).

Decided with the user before autonomy: WAL payload masking deferred to P1 (Phase 1 known
limitation, a torn frame embedding a valid frame).

## Deviations from the plan

- Phase 7 exit asks for a multi-hour run; one hour was run (on demand, not in CI), writers
  paced at 2 000 commits/s, workload mix 15 / 15 / 70.
- M6 is a slice: rule-based planning, no cost model; README milestone M6 left open.
- The storage-engine RFC (`docs/archive/rfcs/0001-storage-engine.md`, plan step 4 and section 7) was
  not drafted; the Phase 7 findings are written as its input.
- Retros were written at P0 close for all phases rather than at each phase close.

## Open risks and questions for the review

1. **The hybrid bet.** After Phases 7b and 7c, V1 holds (5.6× at 5 % delta) and V3 misses
   only for 1 % lookups (8.2×; result materialization is the floor both paths share). Is
   8.2× at 1 % acceptable for the bet, or should V3's threshold be revisited for lookups that
   return thousands of rows? Remaining costs: delta `BTreeMap` lookups (V3 with a large delta:
   4×) and compaction lag (F4).
2. **Commit tail latency** (F3): p95 155 ms for single-row writes at 1 000 commits/s, from
   engine-wide locks held for table-sized work (GC walk, index recheck, checkpoint); not
   attributed per lock yet.
3. **Fresh-snapshot coverage** (F5): representations almost never cover the latest snapshot
   under writes; the RFC must choose wait, gap overlay or bounded staleness.
4. **Row-store memory** (F7): 747 B/row, including the durable mirror decision.
5. **Run length**: one hour instead of multi-hour; RSS growth is allocator retention, but a
   longer run would also exercise rarer interleavings.
6. **Column-primary partitions** (raised at the review, 2026-11-01): the README allows a
   future column-primary partition; P0 made the row store the only authority (ADR-0001). The
   RFC must say what a column-authoritative partition needs: conflict checks by key without a
   row store, durable segments and delta with crash-safe compaction, and point reads.
7. **Reference and optimized implementations (for discussion, not a rule)** (raised at the
   review, 2026-11-01): should each semantic boundary (transaction core, each representation,
   query engine, recovery) have a fixed logical interface with two implementations, a naive
   reference that states the intent and an optimized one, both tested through the interface
   and against each other? P0 already does this informally (`rizzdb-model`, `scan_projected`,
   `lookup_by_scan`, the reference query evaluator, the shadow oracle). Open points: keep
   interfaces logical rather than physical, compare only answered queries (`NotCovered`), the
   reference must not share logic with the optimized path, maintenance cost, and where a
   second implementation is not worth it (codecs, sync primitives).
8. **RFC 0001 not drafted**: the next document to write, from the Phase 7 findings and the ADRs.
9. **Review depth**: Phases 2–7 had agent reviews only; the human review should sample the
   riskiest code — snapshot coverage and delta merge (`rizzdb-txn/src/projection.rs`,
   `rizzdb-column/src/delta.rs`), the index prune and dirty set (`rizzdb-txn/src/index.rs`; the
   Phase 7c spec review found a real exactness bug in the first design) and recovery
   (`rizzdb-log`).

## Review decisions (joint review, 2026-11-02)

1. **V3** (question 1): the verdict stays "falsified narrowly" (lookup 8.2× at 0.97 %). A
   measurement split at the review showed where the time goes at 1 %: finding and fetching the
   rows takes 355 µs through the index against 6 417 µs through the column scan (18×), and
   building the result (`ResultSet` as `Vec<Vec<Value>>`, `exec.rs`) costs about 400 µs on
   both paths. **P1 makes query results columnar** (batches of typed columns, rows assembled
   only at the API boundary), which speeds up every large result and is needed for Arrow and
   the PostgreSQL wire protocol anyway. V3 is then re-run with the unchanged method and
   threshold.
2. **Representation maintenance** (new question at the review, with F5): **synchronous for
   cheap representations, asynchronous for expensive work.** The commit writes to the column
   delta and the index bitmaps directly, so their coverage reaches `visible_ts` and fresh
   snapshots are always covered; segment builds, compaction, rebuilds and expensive
   representations (full-text, vector, remote replicas) stay asynchronous, with a bounded wait
   for coverage as their default and opt-in bounded staleness later. Measured at the review:
   a delta write costs 190 ns per row against a 760 µs median commit. Prerequisite for the
   RFC: the delta and the bitmaps must be readable without blocking writers (append-only
   delta read up to the snapshot; copy-on-write per Roaring container, not per index), or
   commits would wait for running scans (12 ms at 1M rows) and whole-bitmap copies.
3. **Commit tail latency** (question 2, F3): **an invariant, measured first.** At the start of
   P1: per-lock hold-time histograms and a latency run broken down by lock, then the invariant
   "no operation outside the commit holds a lock the commit waits for longer than X ms",
   checked in CI. Fixes follow the numbers: incremental GC (a list of chains changed since the
   last pass instead of a full walk under the store write lock) and checkpoints encoded from a
   pinned snapshot outside the commit lock, both designed to carry over to the paged store.
   The same principle is the prerequisite of decision 2.
4. **Row-store memory** (question 4, F7): **nothing now; lessons into the RFC.** The paged
   store in P1 replaces today's maps. A layout estimate at the review matched the measured
   747 B/row: row data ~170 B (`Value` is 24 B; `Row` is an `Arc<[Value]>`), version map
   ~110 B, **key index ~250 B** (a `BTreeSet<RowId>` per key allocates a whole B-tree leaf,
   ~190 B, for the rare case of a key reused after a delete), checkpoint mirror ~110 B (two
   maps; row data is shared through `Arc`, not copied). RFC lessons: the key index must not
   pay for key reuse in every row; checkpoints come from a snapshot, not a mirror (which goes
   away with decision 3).
5. **Run length** (question 5): **no multi-hour run.** The one-hour run (17 719 observations,
   0 divergences) plus the 10-minute runs after Phases 7b and 7c are accepted as sufficient
   for P0; the plan deviation stays recorded.
6. **Column-primary partitions** (question 6): **a goal of P1**, together with the paged
   store (the user chose this over the agent's recommendation to design a generic interface
   in P1 and prototype later). Coupling points to generalize, found at the review: commit
   conflict checks (`store.changed_after`, `store.key_changed_after`), representation builds
   (`store.committed_at`), checkpoint and recovery (`DurableState`, rows only), and the query
   fallback on `NotCovered` (always the row store). Every authoritative representation must
   offer: changed-after checks by row and key, visible rows at `t`, checkpoint and recovery,
   and answers for any covered snapshot. Decision 2 (synchronous delta) is a prerequisite.
   Risk accepted: two authoritative stores in one phase; P1 planning must order the work so
   the shared interface and its tests come first.
7. **Reference and optimized implementations** (question 7): **a guideline, not a rule**, for
   semantic boundaries (transaction core, authority, representations, query engine,
   recovery): a small reference implementation of the same interface, tests through the
   interface against both, and differential tests between them; exceptions for codecs
   (round-trip properties) and synchronization (loom). First applied in P1 to the authority
   interface: row- and column-primary partitions are tested against a naive reference and
   against each other, and a configuration switch runs the engine on references only.
8. **Next step** (question 8): **RFC 0001 (storage engine), then the P1 plan.** The RFC folds
   findings F1–F9 and decisions 1–7 into one design (authority interface, paged row and
   column stores, synchronous and asynchronous maintenance, structures readable without
   blocking writers, checkpoints from snapshots, WAL retention) and lists its open questions
   (B+tree versus LSM first) for the user; agent review and human review precede the plan.
9. **Code walk** (question 9): none for now; agent reviews and tests are accepted for P0.

The joint P0 review is closed with these decisions (2026-11-02).
