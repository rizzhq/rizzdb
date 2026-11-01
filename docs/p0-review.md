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
- Value hypotheses (after the Phase 7b re-run): **V1 falsified narrowly** (column path 7.6× /
  6.4× / 4.6× the row path at 0 / 1 / 5 % delta; the row-shaped delta store, F9), **V2
  confirmed** (p99 lag 8.3 ms at 10 000 rows/s; 99 ms with compaction), **V3 falsified**
  (index 1.4× / 2.5× the now-fast column scan at 1 % / 0.5 %, 20× at 0.1 %; the index path
  materializes rows, F2), **V4 confirmed** (1.09× memory). In Phase 7, before the column path
  was fixed, V1 was 0.61–0.67× and V3 looked confirmed (20–150×).
- [Phase 7b](specs/phase-7b-column-execution.md), added at the review's request: the column
  path executes on encoded segments; 10-minute correctness re-run with 0 divergences.

## Phases

| Phase | Spec reviews (findings) | Code review findings | Key result |
| --- | --- | --- | --- |
| [0 Foundations](specs/phase-0-foundations.md) | 2 rounds (29) | 14 | Workspace, types, reference MVCC model with random histories |
| [1 Log and recovery](specs/phase-1-log-and-recovery.md) | 2 rounds (25) | 15 | Logical WAL, checkpoints, manifest, `SimVfs` crash harness |
| [2 MVCC transactions](specs/phase-2-mvcc-transactions.md) | 1 round (12) | 10 | SI with first-committer-wins, registry, GC, loom models |
| [3 Row representation](specs/phase-3-row-representation.md) | 1 round (10) | 8 | Range scans, historical reads, `Representation` trait |
| [4 Column representation](specs/phase-4-column-representation.md) | 2 rounds (33) | 12 | Segments, delta merge, two-step compaction, executor |
| [5 Bitmap index](specs/phase-5-bitmap-index.md) | 1 round (12) | 10 | Roaring candidate superset with recheck, decoupled pruning |
| [6 Query core](specs/phase-6-query-core.md) | 1 round (15) | 7 | Logical query, rule-based planner, typed kernels, differential test |
| [7 Experiment](specs/phase-7-experiment.md) | 1 round (17) | 14 | 1M-row workload, shadow oracle, crash loop, V1–V4 |
| [7b Column execution](specs/phase-7b-column-execution.md) | 1 round (14) | 9 | Typed block decode, `Dict` batches, one-pass merge; V1 12 → 7.6×, V3 flips |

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
- The storage-engine RFC (`docs/rfcs/0001-storage-engine.md`, plan step 4 and section 7) was
  not drafted; the Phase 7 findings are written as its input.
- Retros were written at P0 close for all phases rather than at each phase close.

## Open risks and questions for the review

1. **V1, V3 and the hybrid bet.** With F1 fixed, both secondary representations miss their
   threshold for one identifiable reason each: the row-shaped delta store (F9; V1 4.6× at 5 %
   delta) and row materialization in the index path (F2; V3 1.4× at 1 %). Should P1 make the
   delta columnar and the index answer without the row store, and re-run V1/V3, before
   investing further in the hybrid design?
2. **Commit tail latency** (F3): p95 155 ms for single-row writes at 1 000 commits/s, from
   engine-wide locks held for table-sized work (GC walk, index recheck, checkpoint); not
   attributed per lock yet.
3. **Fresh-snapshot coverage** (F5): representations almost never cover the latest snapshot
   under writes; the RFC must choose wait, gap overlay or bounded staleness.
4. **Row-store memory** (F7): 747 B/row, including the durable mirror decision.
5. **Run length**: one hour instead of multi-hour; RSS growth is allocator retention, but a
   longer run would also exercise rarer interleavings.
6. **RFC 0001 not drafted**: the next document to write, from the Phase 7 findings and the ADRs.
7. **Review depth**: Phases 2–7 had agent reviews only; the human review should sample the
   riskiest code — snapshot coverage and delta merge (`nexdb-txn/src/projection.rs`,
   `nexdb-column/src/delta.rs`), the index prune (`nexdb-txn/src/index.rs`) and recovery
   (`nexdb-log`).
