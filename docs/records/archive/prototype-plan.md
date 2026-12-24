# RizzDB Prototype P0 — Implementation Plan

> **Status: P0 implemented (2026-11-01)**; results in
> [experiments/phase-7-results.md](experiments/phase-7-results.md), review brief in
> [p0-review.md](p0-review.md). Originally a proposal. This plan scopes the first runnable prototype described in the README
> ("storage correctness experiment"). Decisions marked **[D]** are recommendations that settle
> an open design question for P0 only; they are meant to be revisited, not frozen.

## 1. Goal and scope

**P0 goal:** run the README's *first end-to-end experiment* — one table, a row representation,
a column projection and a category bitmap index, under concurrent updates, historical snapshot
reads, aggregates, facet filters and background compaction — with **every result checked
against a reference MVCC model at the same snapshot**, and survive injected crashes.

P0 covers README milestones **M1–M5** fully and a **minimal slice of M6**.

| In scope | Out of scope (later) |
| --- | --- |
| Embedded Rust library, single node, single process | SQL parser/binder (M7), network server, PG wire |
| One-or-more tables with a fixed schema, `RowId`-keyed | Schema evolution beyond "create table" |
| Snapshot isolation, first-committer-wins | Serializable, read committed, predicate locks |
| Logical WAL + checkpoints, crash recovery | Physical page logging, on-disk B+tree/LSM |
| In-memory versioned row store (authoritative) | Larger-than-memory data |
| Column segments + delta merge + compaction | Advanced encodings beyond dict/RLE/bit-pack |
| Bitmap/facet index with build lifecycle | Inverted, full-text, HNSW, extensions |
| Rust query builder: scan/filter/project/aggregate | Cost-based memo optimizer, joins |
| Reference model, property tests, crash tests, simulation | Distributed anything (M8) |

### 1.1 What P0 validates and what it does not

P0 validates that the design is **correct**. It does not validate that the design is
**worth it**. Results must not be read as evidence for claims P0 cannot support.

**Validated by P0:**

1. **Snapshot equivalence** (invariant 1): row, column and index access paths return the
   same result at the same snapshot under concurrent updates, compaction and index rebuilds.
2. **The coverage contract** (invariant 5): a projection or index never serves stale data;
   it returns `NotCovered` instead. "Transactions commit logical changes, representations
   materialize them" is implementable without gaps.
3. **Column delta merge by `RowId`**, including compaction and historical snapshots.
4. **Atomic publication and safe reclamation** (invariants 2 and 6) with one GC horizon for
   all representations.
5. **Durable recovery from a logical WAL** (invariant 3) at every simulated crash point.
6. **Deterministic index lifecycle** (invariant 7), including consumer disconnect and rebuild.
7. **The verification method**: a reference model plus deterministic simulation finds real
   bugs. Every later phase depends on this.
8. **Relative overheads and the value hypotheses** in Phase 7, in memory only.

**Not validated by P0:**

| Area | Why not | Risk if wrong |
| --- | --- | --- |
| Competitive performance against PostgreSQL, DuckDB, ClickHouse | In memory, no optimizer, no SQL; numbers are not comparable | High: this is the value thesis |
| Larger-than-memory data, pages, buffer pool, B+tree vs LSM | Deferred by ADR-0001 | High: most real MVCC complexity lives here |
| Persisted secondary representations and their reconciliation at recovery | P0 rebuilds them after every restart (ADR-0012) | High: part of invariant 5 stays untested; rebuild does not scale |
| Schema evolution vs column segments (README open question 4) | No `alter table` in P0 | Medium |
| Commit throughput, OLTP vs analytics interference with real I/O | Single sequencer, fsync per commit, no disk I/O on reads | Medium |
| Cost-based access-path selection | Rules only | Medium |
| Approximate access paths (HNSW, filtered ANN with exact visibility) | Out of scope | Medium |
| SQL semantics, PostgreSQL compatibility, serializable, extensions, multiple partitions, distribution | Milestones M7–M8 and later | Low for P0 |

The three high-risk deferred areas are the first candidates for P1 (see section 7).

**Decided (2026-10-31):** persisted column segments with recovery reconciliation are **not** a
P0 stretch goal. They are the **first item of P1**, designed together with the paged
authoritative store, because both change the WAL retention rules.

## 2. Design decisions for P0

Each decision is recorded in full as an ADR: D*n* corresponds to
[`docs/adr/000n-…`](../adr/README.md) (D10 = ADR-0010, D11 = ADR-0011, D12 = ADR-0012). The ADRs are
authoritative; this section is a short summary and the ADRs contain the exact rules.

**[D1] Authoritative state = in-memory version chains + logical WAL + checkpoints.**
Answers open questions 1 and 2 *for P0*: no on-disk B+tree or LSM yet. The row store is an
ordered map `RowId -> VersionChain` held in memory; durability comes from a logical
commit log plus periodic full checkpoints. This keeps P0 focused on visibility, publication and
recovery semantics. The `RowRepresentation` trait stays narrow enough that a paged B+tree can
replace it in P1.

**[D2] Logical-only WAL.** One record per committed transaction or DDL statement
(`CommitRecord`, `CatalogRecord`), framed as `len | crc32c | payload`, in segment files.
No separate "commit marker": the fully written, valid record *is* the commit decision.
Recovery checks that `commit_ts` values are contiguous and truncates only a genuinely torn tail.
Checkpoints keep original commit timestamps and the ID high-water marks.

**[D3] Single commit sequencer, many readers.** Transactions run concurrently and buffer private
write sets; `commit()` enters one serialized section that validates conflicts, assigns
`commit_ts`, appends to WAL, fsyncs (group commit is a later optimization), applies to the row
store, then advances `visible_ts`. Readers only see `commit_ts <= visible_ts`.
This gives a trivially contiguous publication prefix (question 3). A failed fsync returns
`CommitOutcomeUnknown` and poisons the engine. Secondary representations attach to an
in-memory commit stream without a gap between snapshot and subscription.

**[D4] Timestamps.** Hybrid-free monotonic `u64` counter; `TxnId` is a separate counter and
never reused as a timestamp. `RowId` sequences are never reused; high-water marks are
checkpointed. `Snapshot { read_ts, catalog_version }` as in the README.

**[D5] Conflict rule.** Snapshot isolation, first-committer-wins: abort if any key in the write
set has a committed version with `commit_ts > txn.read_ts`. Write skew is allowed and tested
as *expected* behavior. Read-your-writes is one executor-level overlay applied on every access
path. A PK change is delete plus insert with a new `RowId`.

**[D6] Snapshot retention.** A `SnapshotRegistry` tracks pinned `read_ts` values (open
transactions, explicit pins, index builds, checkpoints in progress). `gc_horizon = min(pinned)`,
with pinning and horizon computation under one lock. GC keeps the version visible at the
horizon plus all newer versions (question 6).

**[D7] Column representation = segment at `T0` + deltas `(T0, T]`, merged by `RowId`.**
A segment is built from a consistent snapshot `T0` of a partition and stores, per row, its
`RowId`. Reads at `T >= T0` merge: segment rows, minus rows whose newer version or tombstone
committed in `(T0, T]`, plus those newer versions. Reads at `T < T0` are **not covered** and
fall back to the row store. Coverage = `[T0, complete_through]`, where `complete_through` is the
contiguous applied prefix of the commit stream (question 5). Segments are in memory only in
P0 and rebuilt after recovery.

**[D8] Bitmap index = candidate superset + recheck.** Per distinct value a roaring bitmap of
row ordinals (a per-partition `RowId.sequence` fits in a `RoaringTreemap`). Bitmaps are
a *superset* of the rows whose visible version has that value at any covered snapshot.
Coverage has a lower bound `max(build_ts, last_prune_horizon)`, so `READY` alone does not allow
use. Query = bitmap candidates, then visibility + value recheck against the row store or column
scan. False positives cost only performance; exactness is an optimization measured later.

**[D9] Own lightweight batch type, Arrow later.** `Batch { row_ids, columns: Vec<ColumnVec> }`
with typed vectors and validity bitmaps. Keeps dependencies small; an Arrow conversion layer
and a DataFusion evaluation are P1 items (question 9).

**[D10] Data types:** `Int64`, `Float64`, `Bool`, `Text`, `Json` (stored as validated text +
parsed on demand), all nullable. Floats are canonicalized (`-0.0`, NaN), `SUM(Int64)` errors on
overflow, and float aggregates are compared with a tolerance.

**[D11] Deterministic I/O seam.** All file access goes through a `Vfs` trait with a real
implementation and a simulated one that can lose unsynced data, tear writes and fail fsync.
Directory entries are durable only after a directory fsync. All concurrency in simulation
tests, including transaction drivers, runs on a seeded scheduler so every failure is
reproducible from a seed.

**[D12] Catalog, DDL and manifest.** DDL is a WAL record through the commit section. A single
checkpointer writes versioned `MANIFEST-<n>` files and deletes unreferenced files at recovery.
Column projections and indexes keep only their definitions durable and are rebuilt after
recovery.

## 3. Workspace layout (start small)

Start with a subset of the README tree; split further only when a crate gets unwieldy.

```text
rizzdb/
├── Cargo.toml                 # workspace, shared lints, MSRV, edition 2024
├── crates/
│   ├── rizzdb-core/            # RowId, TxnId, Timestamp, Snapshot, schema, Value, Batch, errors
│   ├── rizzdb-log/             # Vfs, WAL segments, CommitRecord codec, checkpoints, recovery
│   ├── rizzdb-txn/             # Txn, write sets, sequencer, SnapshotRegistry, conflict check
│   ├── rizzdb-storage/         # Representation traits, row store, column segments, bitmap index
│   ├── rizzdb-query/           # Query builder, operators (scan/filter/project/agg), access-path choice
│   └── rizzdb-embedded/        # Database handle tying it together; public API
└── tests/
    ├── model/                 # reference MVCC model (pure, no I/O)
    ├── differential/          # all access paths vs model
    ├── recovery/              # crash injection over the simulated Vfs
    └── e2e/                   # first end-to-end experiment harness
```

Tooling: `cargo nextest`, `proptest`, `roaring`, `crc32c`, `parking_lot`, `thiserror`,
`serde_json`, `criterion` (only for overhead measurement). CI: fmt, clippy `-D warnings`,
tests, a nightly long-running simulation job with random seeds.

## 4. Phases

Each phase ends with explicit **exit criteria**; a phase is not done until they pass in CI.

### Phase 0 — Foundations and the reference model (≈1 week)

- Workspace skeleton, CI, lints.
- `rizzdb-core` types; `Value` ordering and equality semantics including NULL.
- **Reference model** in `tests/model`: `BTreeMap<RowId, Vec<(commit_ts, Option<Row>)>>`
  with `begin`, `write`, `commit` (SI conflict rule), `read(snapshot)`, `scan(snapshot)`.
  It is deliberately naive — it is the oracle.
- History generator: random sequences of begin/insert/update/delete/commit/abort/read.

*Exit:* model passes hand-written SI anomaly tests (lost update prevented, write skew
allowed, read-your-writes, aborted writes invisible).

### Phase 1 — M1: logical log and recovery (≈2 weeks)

- `Vfs` trait + `StdVfs` + `SimVfs` (unsynced-data loss, torn writes, fsync errors).
- WAL segment writer/reader, `CommitRecord` and `CatalogRecord` codecs with format version
  and CRC32C (ADR-0002).
- Catalog and DDL records, versioned manifests, orphan cleanup (ADR-0012).
- Checkpoint: the full latest-committed state at a `checkpoint_ts` with original commit
  timestamps, the catalog and the ID high-water marks.
- Recovery: load newest valid manifest → checkpoint → replay WAL records with
  `commit_ts > checkpoint_ts`, checking contiguity → re-persist with a checkpoint and a fresh
  segment (torn tails are never truncated in place) → set `visible_ts`.

*Exit:* property test — for random histories and a crash at any I/O step, the recovered state
equals the model state after commit `k` for some `k` with `last_acknowledged <= k <=
last_written`. Commits that returned `CommitOutcomeUnknown` may be present or absent.
No `RowId` or `TxnId` that appears in a durable record is reused after a restart.
Replay is idempotent (recovering twice is a no-op).

### Phase 2 — M2: MVCC transactions (≈2 weeks)

- `Txn` with private write set and read-your-writes overlay.
- Commit sequencer per [D3]; abort path; `visible_ts` publication.
- `SnapshotRegistry` and version GC per [D6].
- Concurrency tests on the deterministic executor: record for each transaction its
  `read_ts`, reads and results, write set, outcome and `commit_ts`. The model recomputes the
  expected outcome of every commit and the expected result of every read (ADR-0005).

*Exit:* differential test (engine vs model) over ≥10k random concurrent histories; atomic
publication check (a reader never observes a partial transaction); GC never removes a version
visible to a pinned snapshot.

### Phase 3 — M3: row representation (≈1 week)

- Formalize `RowRepresentation`: `get(row_id, snapshot)`, ordered `scan(range, snapshot)`,
  `apply(CommitRecord)`.
- (The primary-key → `RowId` index moved to Phase 2, where SI key conflicts need it.)

*Exit:* point lookups and ordered range scans match the model for arbitrary historical snapshots
above the GC horizon; PK rules of ADR-0005 hold (`DuplicateKey` for a visible key,
`WriteConflict` for a concurrently committed one).

### Phase 4 — M4: column representation (≈3 weeks, largest risk)

- Segment format (in memory first, serializable): per-column encoded vectors (dictionary for
  `Text`, bit-packed/delta for `Int64`, plain for others), zone maps, `RowId` column.
- Segment builder from snapshot `T0` (pins `T0` while building).
- Delta layer fed by the commit stream; `complete_through` tracked as a contiguous prefix.
- Snapshot-correct merge-on-read per [D7]; uncovered snapshots report "not covered".
- Background compaction: build a new segment at `T0' > T0`, catch up, swap atomically in the
  representation catalog, release the old segment only after no reader references it.
- Segments are in memory only. After recovery, projections are rebuilt and report
  "not covered" until done (ADR-0012).

*Exit:* differential tests — column scan == row scan == model for every snapshot in coverage,
including during and across compaction; deliberately lagging delta application never yields
stale results (it yields "not covered" instead).

### Phase 5 — M5: index framework + bitmap/facet index (≈2 weeks)

- Representation catalog with lifecycle `REGISTERED → BUILDING → CATCHING_UP → READY`
  (and `FAILED`, `DROPPED`). Definitions are durable in the catalog; state is in memory and
  restarts at `REGISTERED` after recovery (ADR-0012).
- Generic builder: pin snapshot, backfill, consume commits after it, publish when
  `complete_through >= visible_ts` at a publication point.
- Bitmap index per [D8]; facet counts (`value → count`) computed via recheck.
- Interrupted build (crash in any state) restarts deterministically.

*Exit:* index-assisted filter/facet results == model for all covered snapshots; a crash
injected in every lifecycle state recovers to a valid state; the index is never used by a query
before `READY` or outside its coverage interval.

### Phase 6 — M6 slice: query core (≈2 weeks)

- Builder API, for example:
  `db.query(&snap).table("items").filter(col("category").eq("x")).group_by("category").agg(sum("value"))`.
- Operators over `Batch`: scan (row | column | index-assisted), filter, project, hash
  aggregate (count/sum/min/max/avg), limit, order-by on small results.
- Access-path selection: simple rules first (coverage → index if selective → column for wide
  scans → row for point lookups), with a `force_access_path` override used by tests. A forced
path that is not covered fails with `NotCovered` instead of falling back, and tests report how
often that happens. Forced-path tests use `wait_for_coverage` (ADR-0008).
- `EXPLAIN`-style plan printing.

*Exit:* every query in the differential suite returns identical results (float aggregates
within tolerance, ADR-0010) under every covered forced access path at the same snapshot,
inside read-only and read-write transactions. At least 90 % of forced column and index
executions in the suite must be covered, so the criterion cannot pass vacuously.

### Phase 7 — First end-to-end experiment (≈2 weeks)

- Generator: ≥1M rows with `id`, `category` (Zipf-distributed), `value` (`Int64`), `payload`
  (JSON), loaded in batched commits through the normal commit path.
- Workload driver: concurrent random updates/deletes/inserts, historical snapshot reads,
  aggregates, facet filters, background compaction and index rebuilds.
- Oracle: the model checks the recorded transaction history (ADR-0005); every query result is
  compared at its snapshot.
- Crash loop: run under `SimVfs`, crash at random points, recover, continue, compare.
- Measurements (not claims): write amplification, delta backlog, snapshot pin duration,
  compaction throughput, memory per row, p50/p95/p99 for point read/update/scan.
- **Value hypotheses.** Each is falsifiable and measured in memory on the 1M-row table. The
  thresholds are initial guesses and are fixed in the Phase 7 spec before measuring.
  A falsified hypothesis is a valid result, not a failed phase.

  | # | Hypothesis | Measurement |
  | --- | --- | --- |
  | V1 | A column scan with up to 5 % of rows in the delta store is at least 5× faster than a row-store scan | `SUM(value) GROUP BY category`, forced column vs forced row path, delta fraction 0 %, 1 %, 5 %, 20 % |
  | V2 | Projections and indexes keep up with writes: p99 lag of `complete_through` behind `visible_ts` is at most 100 ms at 10k updated rows/s | Lag sampled during the workload |
  | V3 | A facet filter of at most 1 % selectivity is at least 10× faster through the bitmap index with recheck than through a column scan | Forced index vs forced column path, varying selectivity |
  | V4 | Total memory with one projection and one index is at most 2× the row store alone | Memory with and without secondary representations |

- Short findings write-up feeding the storage-engine RFC, including the verdict on V1–V4.
- *Outcome (2026-11-01):* V1 falsified (column path 0.61–0.67× the row path, caused by row
  materialization in the query path), V2–V4 confirmed; one-hour run instead of multi-hour.
  See [phase-7-findings.md](experiments/phase-7-findings.md).
- *Phase 7b re-run (2026-11-01, [spec](phases/phase-7b-column-execution.md)):* with the column
  path executing on encoded segments, V1 reaches 7.6× / 6.4× / 4.6× at 0 / 1 / 5 % delta
  (still falsified at 5 %, by the row-shaped delta), and V3 flips to falsified at 0.5–1 %
  selectivity (2.5× / 1.4×): the index path now materializes rows against a fast column scan.
- *Phase 7c re-run (2026-11-01, [spec](phases/phase-7c-columnar-delta-and-exact-index.md)):*
  columnar delta and exact index answers: V1 confirmed (7.8× / 6.6× / 5.6×), V3 lookups 8.2× /
  12.2× / 55.4× at 1 / 0.5 / 0.1 % (falsified narrowly at 1 %; counts 51–214×), V2 and V4
  confirmed (V4 1.07).

*Exit:* a multi-hour run with zero divergences and zero recovery failures; measurements and
V1–V4 results recorded in `docs/`.

**Total:** roughly 15 engineer-weeks for one person, with Phase 4 being the main schedule risk.

## 5. Testing strategy summary

| Layer | Technique |
| --- | --- |
| Codecs (WAL, checkpoint, segment) | Round-trip property tests, corrupted-byte fuzzing (`cargo fuzz`) |
| MVCC | Engine vs reference model on random histories; SI anomaly catalogue |
| Representations | Differential: row vs column vs index vs model at identical snapshots |
| Recovery | `SimVfs` crash at every I/O step, idempotent replay |
| Concurrency | Seeded deterministic scheduler; `loom` for the sequencer/publication core |
| Lifecycle | Crash injected in each index/compaction state |

Every failing random test must print its seed and be reproducible with
`RIZZDB_SEED=<seed> cargo nextest run <test>`.

## 6. Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Column delta-merge semantics get subtle (updates moving rows between segments, deletes) | Keep `RowId` in every segment; merge by `RowId`, never by position; build differential tests before optimizations |
| Simulation infrastructure eats the schedule | Build `SimVfs` minimal in Phase 1 and extend only when a phase needs it |
| In-memory authority hides real storage problems | Accepted for P0; trait boundary + P1 plan for a paged row store |
| Single sequencer limits throughput | Accepted; P0 is a correctness experiment. Group commit is a contained follow-up |
| Scope creep toward SQL | SQL frontend explicitly deferred to M7; builder API is enough for the experiment |

## 7. Deliverables after P0

- Working embedded library with the builder API.
- Reference model and differential/recovery suites, runnable in CI.
- End-to-end experiment harness and recorded measurements.
- Storage-engine RFC (`docs/archive/rfcs/0001-storage-engine.md`) updated with what P0 learned:
  version encoding, WAL/checkpoint formats, `read(snapshot)`, `commit()`, `compact()` and
  recovery state machines.
- Input for the P1 plan. It starts from the high-risk areas P0 does not validate
  (section 1.1). First item: persisted secondary representations with recovery
  reconciliation, designed together with a paged authoritative store (B+tree vs LSM). Then
  schema evolution against column segments. The WAL payload masking deferred from Phase 1
  (a torn frame embedding a valid frame) belongs to the same WAL format change.
  The V1–V4 results decide how much P1 invests in the hybrid design.

## 8. Immediate next steps

Each phase follows the cycle in [development-process.md](../development-process.md):
design spec + ADRs → agent implementation per work item → review → phase close.

1. ~~Convert D1–D11 into ADRs with status `Proposed` (`docs/adr/`).~~ Done: ADR-0001–ADR-0011, plus ADR-0012 from the first agent review.
2. Phase 0 design: write `docs/archive/phases/phase-0-foundations.md`, resolve its open questions, and
   accept the ADRs it relies on.
3. Phase 0 implementation: workspace skeleton, build commands in `AGENTS.md`, CI and the reference model.
4. Draft RFC 0001 in parallel with Phase 1, since the WAL/checkpoint formats are its core.
