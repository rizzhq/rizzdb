# NexDB Prototype P0 — Implementation Plan

> **Status: proposal.** This plan scopes the first runnable prototype described in the README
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

## 2. Design decisions for P0

Each decision is recorded in full as an ADR: D*n* corresponds to
[`docs/adr/000n-…`](adr/README.md) (D10 = ADR 0010, D11 = ADR 0011). The ADRs are
authoritative; this section is a summary.

**[D1] Authoritative state = in-memory version chains + logical WAL + checkpoints.**
Answers open questions 1 and 2 *for P0*: no on-disk B+tree or LSM yet. The row store is an
ordered map `RowId -> VersionChain` held in memory; durability comes from a logical
commit log plus periodic full checkpoints. This keeps P0 focused on visibility, publication and
recovery semantics. The `RowRepresentation` trait stays narrow enough that a paged B+tree can
replace it in P1.

**[D2] Logical-only WAL.** One record per committed transaction:
`CommitRecord { commit_ts, txn_id, catalog_version, mutations: Vec<RowMutation>, crc }`,
length-prefixed, CRC32C-checked, in segment files. A torn tail record is truncated at recovery.
No separate "commit marker": the fully written, checksummed record *is* the commit decision.

**[D3] Single commit sequencer, many readers.** Transactions run concurrently and buffer private
write sets; `commit()` enters one serialized section that validates conflicts, assigns
`commit_ts`, appends to WAL, fsyncs (group commit is a later optimization), applies to the row
store, then advances `visible_ts`. Readers only see `commit_ts <= visible_ts`.
This gives a trivially contiguous publication prefix (question 3).

**[D4] Timestamps.** Hybrid-free monotonic `u64` counter; `TxnId` is a separate counter and
never reused as a timestamp. `Snapshot { read_ts, catalog_version }` as in the README.

**[D5] Conflict rule.** Snapshot isolation, first-committer-wins: abort if any key in the write
set has a committed version with `commit_ts > txn.read_ts`. Write skew is allowed and tested
as *expected* behavior.

**[D6] Snapshot retention.** A `SnapshotRegistry` tracks pinned `read_ts` values (open
transactions, explicit pins, index builds, checkpoints in progress). `gc_horizon = min(pinned)`.
Version GC and compaction may only drop versions strictly shadowed below the horizon (question 6).

**[D7] Column representation = segment at `T0` + delete vector + deltas `(T0, T]`.**
A segment is built from a consistent snapshot `T0` of a partition and stores, per row, its
`RowId`. Reads at `T >= T0` merge: segment rows, minus rows whose newer version or tombstone
committed in `(T0, T]`, plus those newer versions. Reads at `T < T0` are **not covered** and
fall back to the row store. Coverage = `[T0, complete_through]`, where `complete_through` is the
contiguous applied prefix of the commit stream (question 5).

**[D8] Bitmap index = candidate superset + recheck.** Per distinct value a roaring bitmap of
row ordinals (a per-partition `RowId.sequence` fits in a `RoaringTreemap`). Bitmaps are
maintained as *superset since horizon*: insert on any version with that value, delete only
during compaction below the GC horizon. Query = bitmap candidates, then visibility + value
recheck against the row store or column scan. Correctness never depends on bitmap exactness;
exactness is an optimization measured later.

**[D9] Own lightweight batch type, Arrow later.** `Batch { row_ids, columns: Vec<ColumnVec> }`
with typed vectors and validity bitmaps. Keeps dependencies small; an Arrow conversion layer
and a DataFusion evaluation are P1 items (question 9).

**[D10] Data types:** `Int64`, `Float64`, `Bool`, `Text`, `Json` (stored as validated text +
parsed on demand), all nullable.

**[D11] Deterministic I/O seam.** All file access goes through a `Vfs` trait with a real
implementation and a simulated one that can lose unsynced data, tear writes and fail fsync.
Concurrency in the simulation runs on a seeded scheduler so every failure is reproducible
from a seed.

## 3. Workspace layout (start small)

Start with a subset of the README tree; split further only when a crate gets unwieldy.

```text
nexdb/
├── Cargo.toml                 # workspace, shared lints, MSRV, edition 2024
├── crates/
│   ├── nexdb-core/            # RowId, TxnId, Timestamp, Snapshot, schema, Value, Batch, errors
│   ├── nexdb-log/             # Vfs, WAL segments, CommitRecord codec, checkpoints, recovery
│   ├── nexdb-txn/             # Txn, write sets, sequencer, SnapshotRegistry, conflict check
│   ├── nexdb-storage/         # Representation traits, row store, column segments, bitmap index
│   ├── nexdb-query/           # Query builder, operators (scan/filter/project/agg), access-path choice
│   └── nexdb-embedded/        # Database handle tying it together; public API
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
- `nexdb-core` types; `Value` ordering and equality semantics including NULL.
- **Reference model** in `tests/model`: `BTreeMap<RowId, Vec<(commit_ts, Option<Row>)>>`
  with `begin`, `write`, `commit` (SI conflict rule), `read(snapshot)`, `scan(snapshot)`.
  It is deliberately naive — it is the oracle.
- History generator: random sequences of begin/insert/update/delete/commit/abort/read.

*Exit:* model passes hand-written SI anomaly tests (lost update prevented, write skew
allowed, read-your-writes, aborted writes invisible).

### Phase 1 — M1: logical log and recovery (≈2 weeks)

- `Vfs` trait + `StdVfs` + `SimVfs` (unsynced-data loss, torn writes, fsync errors).
- WAL segment writer/reader, `CommitRecord` codec with version byte and CRC32C.
- Checkpoint: serialize the full latest-committed state at a `checkpoint_ts`, plus a small
  manifest written via write-temp + fsync + rename + dir fsync.
- Recovery: load newest valid manifest → checkpoint → replay WAL records with
  `commit_ts > checkpoint_ts` → truncate torn tail → set `visible_ts`.
- `RowId` allocation persisted (next sequence per partition derived from replay).

*Exit:* property test — for random histories and a crash at any I/O step, recovered state equals
the model state at the last commit whose fsync returned success, and never contains a commit
that was not acknowledged *and* whose record is incomplete. Replay is idempotent (recovering
twice is a no-op).

### Phase 2 — M2: MVCC transactions (≈2 weeks)

- `Txn` with private write set and read-your-writes overlay.
- Commit sequencer per [D3]; abort path; `visible_ts` publication.
- `SnapshotRegistry` and version GC per [D6].
- Concurrency tests: N threads with random histories; record the actual commit order and
  replay the same order through the model.

*Exit:* differential test (engine vs model) over ≥10k random concurrent histories; atomic
publication check (a reader never observes a partial transaction); GC never removes a version
visible to a pinned snapshot.

### Phase 3 — M3: row representation (≈1 week)

- Formalize `RowRepresentation`: `get(row_id, snapshot)`, ordered `scan(range, snapshot)`,
  `apply(CommitRecord)`.
- Primary-key → `RowId` map (unique, versioned like any other data) to support `id`
  lookups and uniqueness checks at commit.

*Exit:* point lookups and ordered range scans match the model for arbitrary historical snapshots
above the GC horizon; duplicate PK insert is a conflict.

### Phase 4 — M4: column representation (≈3 weeks, largest risk)

- Segment format (in memory first, serializable): per-column encoded vectors (dictionary for
  `Text`, bit-packed/delta for `Int64`, plain for others), zone maps, `RowId` column.
- Segment builder from snapshot `T0` (pins `T0` while building).
- Delta layer fed by the commit stream; `complete_through` tracked as a contiguous prefix.
- Snapshot-correct merge-on-read per [D7]; uncovered snapshots report "not covered".
- Background compaction: build a new segment at `T0' > T0`, catch up, swap atomically in the
  representation catalog, release the old segment only after no reader references it.
- Persist segments + their `T0` in the manifest so recovery does not have to rebuild them
  (or, acceptable for P0: rebuild after recovery and mark not-ready until done).

*Exit:* differential tests — column scan == row scan == model for every snapshot in coverage,
including during and across compaction; deliberately lagging delta application never yields
stale results (it yields "not covered" instead).

### Phase 5 — M5: index framework + bitmap/facet index (≈2 weeks)

- Representation catalog with lifecycle `REGISTERED → BUILDING → CATCHING_UP → READY`
  (and `FAILED`, `DROPPED`), persisted in the manifest.
- Generic builder: pin snapshot, backfill, consume commits after it, publish when
  `complete_through >= visible_ts` at a publication point.
- Bitmap index per [D8]; facet counts (`value → count`) computed via recheck.
- Interrupted build (crash in any state) resumes or restarts deterministically.

*Exit:* index-assisted filter/facet results == model for all covered snapshots; a crash
injected in every lifecycle state recovers to a valid state; the index is never used by a query
before `READY`.

### Phase 6 — M6 slice: query core (≈2 weeks)

- Builder API, for example:
  `db.query(&snap).table("items").filter(col("category").eq("x")).group_by("category").agg(sum("value"))`.
- Operators over `Batch`: scan (row | column | index-assisted), filter, project, hash
  aggregate (count/sum/min/max/avg), limit, order-by on small results.
- Access-path selection: simple rules first (coverage → index if selective → column for wide
  scans → row for point lookups), with a `force_access_path` override used by tests.
- `EXPLAIN`-style plan printing.

*Exit:* every query in the differential suite returns identical results under every forced access
path at the same snapshot.

### Phase 7 — First end-to-end experiment (≈2 weeks)

- Generator: ≥1M rows with `id`, `category` (Zipf-distributed), `value`, `payload` (JSON).
- Workload driver: concurrent random updates/deletes/inserts, historical snapshot reads,
  aggregates, facet filters, background compaction and index rebuilds.
- Oracle: the model runs in lock-step on the recorded commit order; every query result is
  compared at its snapshot.
- Crash loop: run under `SimVfs`, crash at random points, recover, continue, compare.
- Measurements (not claims): write amplification, delta backlog, snapshot pin duration,
  compaction throughput, memory per row, p50/p95/p99 for point read/update/scan.
- Short findings write-up feeding the storage-engine RFC.

*Exit:* a multi-hour run with zero divergences and zero recovery failures; measurements recorded
in `docs/`.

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
`NEXDB_SEED=<seed> cargo nextest run <test>`.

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
- Storage-engine RFC (`docs/rfcs/0001-storage-engine.md`) updated with what P0 learned:
  version encoding, WAL/checkpoint formats, `read(snapshot)`, `commit()`, `compact()` and
  recovery state machines.

## 8. Immediate next steps

Each phase follows the cycle in [development-process.md](development-process.md):
design spec + ADRs → agent implementation per work item → review → phase close.

1. ~~Convert D1–D11 into ADRs with status `Proposed` (`docs/adr/`).~~ Done: ADR 0001–0011.
2. Phase 0 design: write `docs/specs/phase-0-foundations.md`, resolve its open questions, and
   accept the ADRs it relies on.
3. Phase 0 implementation: workspace skeleton, `CLAUDE.md`, CI and the reference model.
4. Draft RFC 0001 in parallel with Phase 1, since the WAL/checkpoint formats are its core.
