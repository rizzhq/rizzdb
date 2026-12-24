# Phase 7 findings

What the first end-to-end experiment taught, as input for the storage-engine RFC
(`docs/archive/rfcs/0001-storage-engine.md`, not yet drafted) and the P1 plan. Numbers are in
[phase-7-results.md](phase-7-results.md); this page interprets them. Findings marked
*inferred* are explained from the code but were not isolated by a dedicated measurement.

## Summary

- **Correctness held.** One hour at 1M rows under concurrent writes, historical reads,
  compaction every 5 s, index rebuilds every minute and checkpoints: 17 719 results equal to the
  shadow oracle, every forced and automatic path equal to the row path, no maintenance panic.
  The crash loop recovered to `A` or `A + 1` in 20 of 20 cycles with representations rebuilt
  correctly. The snapshot-correctness design (coverage intervals, delta merge, candidate
  superset with recheck, `NotCovered` fallback) is sound at this scale.
- **The index pays off; the column projection does not yet.** V3 (bitmap index ≥ 10× at ≤ 1 %
  selectivity) and V4 (1.09× memory) are confirmed with a wide margin; V2 (maintenance lag) is
  confirmed without compaction and sits at the threshold with it. V1 is falsified: the column
  path is *slower* than the row path (0.61–0.67×), because of how the query path consumes the
  segment, not because of the column representation itself (F1).
- **Phase 7b update.** F1 was fixed (the column path now executes on encoded segments) and V1
  and V3 were re-run ([results](phase-7-results.md#phase-7b-re-run)). The column path became
  7.6× faster than the row path at 0 % delta, but V1 still misses 5× at 5 % delta (4.6×)
  because the delta store is row-shaped (F9), and V3 flipped to falsified: against a fast
  column scan the index path's row materialization dominates (F2). Neither secondary
  representation reaches its hypothesis yet; both now fail for one identifiable reason each.
- **Phase 7c update.** F9 and F2 were addressed (columnar delta; exact index answers with a
  dirty set, values from the projection). V1 is now confirmed (7.8× / 6.6× / 5.6×); V3 misses
  10× only for lookups at 0.97 % (8.2×; counts 51–214×). The remaining gaps are result
  materialization (both paths), delta lookups by `BTreeMap` (V3 with a large delta: 4×), and
  compaction lag (F4).
- **Every long-run failure was in the harness**, not in the engine (oracle memory, unbalanced
  workload, a watermark race); see the Phase 7 implementation notes.

## F1: the column path materializes rows

*Resolved in Phase 7b* ([spec](../phases/phase-7b-column-execution.md)): typed block decoding,
dictionary codes in batches, a one-pass merge with the overlay folded in, column subsets and
typed grouping. Column path at 0 % delta: 226 ms → 12.0 ms (row path 152 → 91 ms, as it shares
the grouping); typed micro-measurement 8.0 ms. The text below is the Phase 7 analysis.

The column scan (`Txn::scan_projection` → `DeltaStore::merge_scan`) produces
`Vec<(RowId, Vec<Value>)>` (one heap-allocated `Vec` of three `Value`s per row), applies the
write-set overlay row by row, and `Batch::from_rows` transposes it back into columns. From
there both paths share the same aggregation, which builds a `Vec<Value>` group key per row and
hashes it. The typed kernels never see the segment's encoded columns.

- Evidence: decoding the segment value by value and summing per group takes 75 ms; the column
  path takes 226 ms at 0 % delta; the row path, which clones `Arc`-backed rows without
  decoding, takes 152 ms. The delta fraction barely matters (0.67× at 0 %, 0.63× at 20 %), so
  the cost is in the fixed per-row work.
- `rizzdb-column` exposes only `Segment::value(column, i) -> Value`; there is no access to
  dictionary codes or typed blocks, so even the micro-measurement materializes a `Value` per
  cell. 75 ms is a lower bound for the current API, not for the representation.

**Recommendation (RFC, P1):** make the segment's encoded columns the unit of execution: typed
block iterators (`&[i64]`, dictionary codes plus dictionary), delta merge as a per-block
visibility bitmap plus a small override list instead of a row stream, and grouping on
dictionary codes. Re-run V1 unchanged after that; V1 is the hypothesis that decides how much P1
invests in the hybrid design, and today it measures the query path, not the representation.

## F2: index wins are bounded by row materialization

*Post-Phase-12 fix (bisect, 2026-11-03):* the Phases 8–11 slowdown is bisected to two
commits. 4ae6d0d (Phase 11 delta-log projections) made the dirty-variant index lookup 2.6 →
12.2 ms: `DeltaRoot::fetch` searched the tail and every sorted run per id (48 unmerged tier-0
runs in V3, which runs no executor), although about 95 % of the ids have no delta entry.
b95b2a2 kept a shadow validator alive through V3's timed section (0.97 % lookup 0.79 → 1.21
ms; no longer reproducible at c7434fa). Fixes: a per-generation row set published with the
delta root, so an absent id costs one bit test whatever the run count (23a287b; chosen over a
merge join by agent judgment, delegated 2026-11-02), and a V3 harness that merges the runs
until idle (48 → 3) and drops the validator after validating setup (9de2f58). Dirty variant
now 1.8–1.9 ms, 6.6–6.8× (Phase 12: 12.2 ms, 1.1×; 7c: 2.66 ms, 4.3×); after GC 1.0 ms,
11.9–12.1× (7c: 4.0×). Clean lookups are unchanged by the fixes (9.8–12.0× at 0.97 % in two
noisy sessions on a busier machine than the Phase 12 re-run). See
[Post-Phase-12 fix](phase-7-results.md#post-phase-12-fix-bisect).

*Phase 12 update:* results are columnar (ADR-0021): the V3 lookup moves the fetched columns
into the result instead of building a `Vec<Value>` per row, saving 0.87 ms at 0.97 % on both
paths. Against a same-session baseline (514d209: 5.4×), lookups reach 13.5× / 28.2× / 133.8×
at 0.97 / 0.5 / 0.1 % and counts 55–308×: **V3 confirmed**, excluding client row assembly.
With `to_rows()` on both paths the 0.97 % lookup is 7.4× (assembling 9 718 rows costs 0.44 ms,
about as much as the index lookup itself), a P1 joint-review item. Re-measured in the
same session, the 7c build 846e95f gives 8.1× at 0.97 % and 4.4× with 5 % of rows updated,
the Phase 11 build 514d209 5.7× and 1.1×: Phases 8–11 code slowed the index lookup (dirty
variant: index path 2.5 → 12.2 ms), not the machine and not Phase 12. The cause is not
bisected; the Phase 11 delta-log projection fetch is a hypothesis. Phase 17 item; see
[Phase 12 re-run](phase-7-results.md#phase-12-re-run).

*Phase 7c update:* resolved for clean rows: the index keeps a dirty set (rows touched since the
last settling prune) and answers other candidates from the bitmap alone; values come from a
covering projection; counts use cardinalities. In C2, 1.5 % of candidates were rechecked.
Lookups at 1 % reach 8.2× (counts 51×). With a large delta (5 % of rows updated), the
projection fetch's per-row `BTreeMap` lookups bring the lookup to 4×.

*Phase 7b update:* this is now the reason V3 is falsified. After F1 was fixed, a full column
scan with a code-interval filter takes 4–7 ms at 1M rows, while the index path takes 2.6 ms
at 0.5 % and 5.3 ms at 1 % selectivity, about 0.5 µs per candidate, almost all of it recheck
and row materialization: 1.4–2.5× instead of ≥ 10×. Only at 0.1 % does the index still win
by 20×. The recommendation below becomes a prerequisite for V3, not an optimization.

Phase 7: V3 shows 20–150× at ≤ 1 % selectivity, but only 5× at 5 %, and the index lookup and the index
`COUNT(*)` cost about the same (26.5 vs 27.6 ms at 5 %). Both recheck every candidate against
the row store and materialize the row; the count does not use the bitmap's cardinality.

**Recommendation:** answer `COUNT(*)` and facet counts from bitmap cardinalities when coverage
and the write-set overlay allow it (recheck only rows changed after the index's
`complete_through`); fetch only the needed columns. The false-positive rate is low
(0.33–0.49 %), so the recheck mostly confirms rows rather than rejecting them.

## F3: long readers and maintenance stall commits (*inferred*)

Single-row write transactions, timed from their intended start at 1 000 commits/s, have p50
0.76 ms but p95 155 ms and p99 208 ms. Three things hold an engine-wide lock for work
proportional to the table or the result, all visible in the code:

- `Engine::gc` walks every row chain under the row store's **write** lock, every 100 ms in the
  latency run (a comparable read-only walk, the version count, takes 23 ms).
- The index recheck holds one row-store **read** lock across all candidates: up to hundreds of
  milliseconds for the most frequent categories (Zipf top category ≈ 18 % of rows). Commits
  wait for the write lock to apply.
- `Engine::checkpoint` holds the commit mutex while it encodes the full 1M-row state (76 ms
  every 10 s).

Their shares were not separated. Moving the version count from every 100 ms to once a second
did not change the write p95 (154.3 → 154.7 ms).

**Recommendation:** in the RFC, require that no read path or maintenance step holds an
engine-wide lock for more than a bounded batch: incremental GC (a dirty-chain list instead of a
full walk), rechecks in bounded chunks or against an immutable snapshot of the chains, and
checkpoints from a frozen state outside the commit section (the durable mirror already exists).
Add per-lock hold-time histograms to the engine before P1 performance work, so a run like L1
attributes the tail.

## F4: one maintenance round serializes representations

`maintain_round` maintains every projection, then every index, on one task. A compaction build
(about 0.5 s mean at 1M rows) therefore delays the index pump: with compaction every 10 s, the
index lag p99 equals the projection's (99.2 ms, max 188 ms) instead of 1.9 ms. V2 is confirmed
for the specified pump-only window; with compaction it sits at the 100 ms threshold.

**Recommendation:** one maintenance task per representation (the `Executor` already supports
several), and compaction builds that yield between blocks. This was a deliberate P0
simplification (Phase 4 decision 3); Phase 7 prices it.

## F5: fresh snapshots are rarely covered

In the latency run, 93 % of forced column and 96 % of forced index attempts at a fresh
snapshot were refused with `NotCovered` (a refusal takes microseconds and the reader retries,
so these are attempt counts). The automatic path in the correctness run fell back to the row
store in 7.2 % of queries, and there readers first run the slow row path, which gives
maintenance time to catch up. Coverage trails `visible_ts` by the pump interval, so a query that
starts right after a commit almost always asks for a snapshot the representation has not
reached.

**Recommendation:** decide in the RFC between (a) a short bounded wait for coverage, (b) reading
the gap `(complete_through, read_ts]` from the commit stream or row store as an overlay, the way
the write-set overlay works, or (c) serving latest reads at `complete_through` where the API
allows bounded staleness. Option (b) keeps snapshot semantics and makes the representations
useful for the most common read.

## F6: full checkpoints scale with the database, not with change

WAL-only write amplification is 2.3 (frame headers, row encoding, commit records). With a full
1M-row checkpoint every 10 s at 1 000 commits/s, it is 134: every checkpoint rewrites about
70 MB for about 0.5 MB of logical change. Recovery is fast at this size (open 0.84 s, rebuild of
both representations 0.59 s), and both grow linearly with rows.

**Recommendation:** incremental checkpoints or a paged authoritative store (already the first P1
item), and persisted representations so recovery does not rebuild them from scratch; checkpoint
frequency should follow WAL volume, not wall time.

## F7: the row store dominates memory

The row store costs 747 B per row for about 45 B of logical data (`id`, a short category,
`value`, a small JSON payload half the time). Contributors: per-version `Vec` and `Option<Row>`
chains in a `BTreeMap<RowId, _>`, the primary-key `BTreeMap<Value, BTreeSet<RowId>>`, enum
`Value` cells with `Arc<str>` text, and the `DurableState` latest-state mirror (Phase 2 decision
1), which holds every row a second time. The projection (65 B/row) and the index (3.2 B/row)
are small next to it, which is why V4 passes so easily.

**Recommendation:** V4 says secondary representations are cheap; the row store is the memory
problem. A compact row encoding and dropping the durable mirror (checkpoint from the version
store) are the obvious levers; the paged store in P1 replaces most of this anyway.

## F8: measurement practice

- RSS grew from 2.7 to 8.9 GB in the one-hour run while live heap stayed flat (1.2–1.8 GB): the
  system allocator retains freed memory under many threads. Long runs need a counting allocator
  (or a heap profiler) to tell leaks from retention; consider evaluating jemalloc or mimalloc in
  P1.
- The streaming shadow oracle checks 1M-row runs in bounded memory; its watermark protocol
  (gate, per-thread markers, history pin) is reusable for longer and distributed runs.
- The agent code review found methodology errors that would have changed reported numbers (lag
  understated after a failed window, refusals dropped from latencies, a one-off checkpoint in
  write amplification). Review measurement code before measuring, not after.

## F9: the delta store is row-shaped

*Resolved in Phase 7c*: typed delta columns; a changed row now costs about 115 ns (was 170 ns),
V1 is 5.6× at 5 % delta. What remains per changed row is the delta's `BTreeMap` walk and the
insertion-point search; a delta sorted by `RowId` in blocks would remove the former.

(Phase 7b.) Each changed row costs about 170 ns on the column path at 1M rows, so V1 falls
from 7.6× at 0 % delta to 4.6× at 5 % and 2.7× at 20 %. The delta store keeps every projected
version as a `Vec<Value>` in a `BTreeMap<RowId, Vec<_>>`: the merge walks the map, finds each
row's segment position, and pushes its values one by one (text through a dictionary lookup).
The segment part costs about 12 ns per row.

**Recommendation:** a columnar delta (typed per-column append buffers with a `RowId` index and
a visibility bitmap over the segment, rebuilt or extended by the pump), so the merge appends
typed slices instead of values; or compaction triggered by the delta fraction, which bounds
the cost instead of removing it. V1 should be re-run after either.

## Open questions for the RFC

1. Execution over encoded columns (F1, done in Phase 7b with an own `Dict` variant): keep the
   own batch type, or adopt Arrow arrays now (ADR-0009 deferred Arrow)? A columnar delta
   (F9) is the next step either way.
5. Index answers without row materialization (F2): bitmap-cardinality counts and column
   fetches from the projection instead of the row store, so V3 can be re-run.
2. Gap overlay for fresh snapshots (F5): which source — commit stream, row store, or both?
3. Lock discipline (F3): bounded critical sections as an invariant, enforced by hold-time
   metrics in CI?
4. Checkpoint model (F6): incremental checkpoints on the in-memory store, or go straight to the
   paged store?
