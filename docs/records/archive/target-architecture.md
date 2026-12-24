# RizzDB Target Architecture (Historical)

> **Status: superseded historical design note.** All restructuring milestones described here
> (`MS-0036`–`MS-0041`) have landed. See [docs/architecture.md](architecture.md) for the current
> system architecture; this document is retained in place only so links from accepted
> [ADR-0077](adr/0077-target-architecture-one-plan-and-executor.md) and closed milestone/issue
> records remain valid.

The lower layers stay: `Vfs`, WAL, manifest, LSM run formats, compaction, MVCC snapshots, group
commit, parser, binder and the verification stack. Two layers are designed anew: everything
between the bound statement and rows, and the derived indexes with their place in the commit
path. The aim is that each rule holds in one place because of how the code is built, not because
of discipline and lints.

## 1. Product envelope

Targets, not measured properties. One node replaces PostgreSQL, a search engine and an
analytical store for a mid-sized application.

| Parameter | Target |
| --- | --- |
| Data vs. RAM | No architectural ceiling for tables or any index; verified on data 10× RAM |
| Transaction size | Bounded by disk only |
| Read-write transaction duration | Configurable; a long one does not block other writers |
| Value size | 1 GiB per value; large values stored out of row |
| Isolation | Snapshot isolation plus `SELECT ... FOR UPDATE` / `FOR SHARE`; serializable later |
| Commit | Under the global lock: sequencing and WAL append only |
| Query larger than memory | Sort, aggregate and hash join spill to disk |
| Query parallelism | Several threads per query for scans, aggregates and joins |
| Result delivery | Always streamed from the root operator |
| Crash recovery | Proportional to WAL since the last checkpoint; no full index rebuild |

Out of the envelope: multi-node distribution. Primary-follower replication and point-in-time
recovery belong to it but are built on the finished core.

## 2. Principles

1. **One rule, one place, enforced by types and module visibility.** The AST does not leave
   `rizzdb-sql`. The execution layer receives a typed plan only, so re-resolving a name or a
   type is impossible, not forbidden.
2. **A type is final after binding.** Every expression node carries a concrete type that
   execution may not change. A mismatch is a bind error, never a runtime repair.
3. **A fast path is a plan, not a bypass.** Primary-key reads, full-text and facets are scan
   variants the optimizer chooses; they share the filter, sort and limit operators of every
   other query.
4. **Resources are enforced at the operator boundary.** Memory is reserved before allocation
   through one interface; cancellation is checked when a batch is handed over. The query context
   is an explicit value, not a thread-local.
5. **Everything durable is in the manifest and replayed from the WAL.** No structure follows
   "rebuild when stale".
6. **Nothing proportional to data size is resident by necessity.** Resident state has a fixed
   cap or is evictable.
7. **No work proportional to data happens under the global commit lock.**
8. **Oracles that run continuously prove correctness.** A property no machine can check is not
   an exit criterion.

## 3. Query engine

Every statement takes the same road: parser, binder, logical plan, optimizer, physical operator
tree, batches streamed to the client.

| Layer | Content | Home |
| --- | --- | --- |
| AST | Parser output | Private to `rizzdb-sql` |
| Bound statement | Slots instead of names, final types, parameters as `Param` nodes | Output of `rizzdb-sql` |
| Logical plan | One relational algebra for every statement | `rizzdb-exec`, the planning and execution crate (ADR-0079) |
| Physical plan | Pipelines of operators with chosen access paths | Same crate |

**Logical algebra.** Sources: table scan, virtual table scan (`pg_catalog`,
`information_schema`), `Values`, table functions (full-text and JSON path search), CTE
references. Relational nodes: filter, projection with expressions, join (inner, left, semi,
anti; right and full later), aggregate, sort, limit, distinct, set operations. A subquery is an
`Apply` node the optimizer rewrites into an ordinary join where it can; the rest runs as an apply
operator. `INSERT`, `UPDATE` and `DELETE` are nodes over a child plan; `RETURNING` is a
projection. DDL, transaction control and `SET` are utility statements outside the algebra.
Window functions and recursive CTEs are later nodes of the same algebra.

**Optimizer.** Fixed stages (ADR-0079): simplification and constant folding; decorrelation;
predicate and limit pushdown with projection pruning; join ordering from row counts and
distinct-value estimates collected at flush and compaction; access-path selection, where
primary-key point and range reads, ordered index, bitmap, full-text top-K and JSON path are
alternatives of one physical scan priced by one cost model; order and limit enforcement; a
checker that verifies schema, types and ordering of every node.

**Execution.** One vectorized expression evaluator for all expressions, functions resolved to a
registry id at bind time. One batch type (`Batch`). A physical plan is push pipelines
(ADR-0078): a source hands out batches, stateless transforms pass them on, a sink with
per-worker state ends the pipeline; a blocking operator is the sink of one pipeline and the
source of the next. The first driver is single-threaded; a parallel driver runs the same
operators. The driver is resumable, so results always stream to pgwire and a bounded portal
suspends the pipeline. An engine-wide plan cache keyed by statement text, parameter types and
catalog version keeps primary-key reads as fast as a dedicated path.

**Resources.** The query context (memory account, cancel flag, deadline, limits, statement time)
is passed explicitly to every stage, operator and storage call; no thread-local carries
per-statement state (ADR-0080). Blocking operators reserve memory through one interface before
they allocate and spill when a reservation is refused (the first version returns an error
instead; the interface does not change). A batch is created through the context, capped in rows
and bytes, and carries its reservation. The pipeline driver checks cancellation at every batch
handover. Every tree walk goes through one visitor with a depth check, so a tree produced by a
rewrite cannot overflow the stack.

## 4. Transactions and commit

Snapshot isolation, first-committer-wins, group commit with three watermarks and transactional
DDL stay.

**Commit in four steps.**

1. Prepare, outside locks: row images, conflict keys and finished deltas for every index,
   including text tokenization and JSON flattening.
2. Sequence, under the global lock: conflict check, timestamp, WAL append. Cost proportional to
   the transaction's key count.
3. Durability, outside the lock: the group leader syncs.
4. Publish in timestamp order: insert prepared changes into memtables and index deltas. No
   computation.

**Large transactions** (ADR-0081). A small transaction stays one WAL record. A large one writes
chunks tagged with its id, outside the commit lock; a final commit record makes them valid and
recovery discards chunks without one. A write set above a memory threshold spills to private
sorted run files the transaction reads its own writes from; publish installs those runs instead
of filling a memtable. Validation of a large transaction runs in passes, with a bounded last
step under the lock.

**Row locks** (ADR-0082). `FOR UPDATE` and `FOR SHARE` as an in-memory lock table in the
transaction layer with FIFO waiting, a timeout and deadlock detection; `UPDATE` and `DELETE`
lock the rows they write. Contention on a hot row waits instead of failing with a
serialization error. First-committer-wins stays the authority: a statement that waited re-runs
on a new snapshot when no earlier statement of its transaction used the old one.

**State machines.** The transaction layer combines at least eight state machines and gates. The
target is one engine lifecycle and one schema-change lock per table; the exact shape needs an
inventory.

## 5. Derived indexes as segments

Bitmap, full-text and JSON path indexes share one lifecycle of separate segment files; no index
data is stored inside data runs (ADR-0083). Ordered indexes already are LSM trees of their table
and do not change.

- **In-memory delta** with a fixed cap, filled at publish from prepared changes.
- **Segment:** an immutable file covering a timestamp range, written by flushing the delta, live
  once a synced manifest edit references it.
- **Segment merging** runs in maintenance beside compaction, by the index's own policy: one base
  segment and a small bounded number of delta segments, merged into the base before they hold
  more than a few percent of its rows.
- **Recovery** loads segments from the manifest and replays only the delta from the WAL.
- **Snapshot reads:** segments and delta answer exactly for rows outside the dirty set; dirty
  rows are rechecked against the row version (ADR-0008).
- **Memory:** segments are read through the shared block cache; decoded bitmaps of hot values
  are cached.

| Index | Segment content |
| --- | --- |
| Bitmap / facet | Base: value to row bitmap. Delta: per value the rows that gained and the rows that lost it; the lost value comes from the row image of commit preparation, so no per-row latest-value table and no masking of older segments |
| Full-text | Term dictionary, postings, document lengths, deleted bitmap; 64-bit row identity; BM25 statistics summed over segments |
| JSON path | The bitmap format keyed by path and value |

## 6. Storage, memory and catalog

- **One memory manager with fixed shares** for block cache, write buffers, index deltas and the
  query pool; no component absorbs another's overage.
- **Run metadata through the cache:** Bloom filters and block indexes are evictable.
- **Large values out of row** in a separate file, the row holding a reference.
- **The LSM authority moves out of `rizzdb-txn`** behind a narrower storage trait.
- **The reference store is test-only**, kept as an oracle.
- **Statistics for the optimizer** (row count, min, max, distinct-value estimate per column) are
  computed at flush and compaction and stored with the run.
- **The catalog version** keys the plan cache and triggers re-planning of a prepared statement.

The two lookups of a key read (key to row id, row id to row) stay: a stable row id is what lets
indexes reference a row without rewriting when its key changes.

## 7. Verification and exit gates

A milestone's exit gate is the set of automatic oracles passing on its closing commit. A blind
audit still runs once per milestone; its findings become new oracle cases and are not a gate.

| Oracle | What it guards |
| --- | --- |
| Type and value agreement | Every value leaving the root operator has the type the plan declared; runs in all differential and fuzz tests |
| Resources | SQL fuzzing under a hard allocator cap at a multiple of the query budget and a deadline; a crash, a cap overrun or a late cancel is a finding |
| Old vs. new engine | Same statement on both, same result; during the migration only |
| Index vs. scan | After every simulated crash and recovery each index returns what a full table scan returns |
| Data larger than memory | Nightly run with a 64 MiB budget over gigabytes of data: no crash, bounded peak memory |
| PostgreSQL differential | `pg_regress`, SQLancer, Hermitage, drivers and ORMs |
| Concurrency and crashes | `SimVfs`, loom, shuttle, crash campaign |
| Performance | The four benchmark suites; a regression above 10% is a finding |

## 8. Migration

The database passes every existing test after each step. The new engine is built beside the old
one and replaces it at once when the differential oracle shows no difference.

| Step | Milestone | Content | Gate |
| --- | --- | --- | --- |
| 1 | `MS-0036` | ADRs for the plan algebra, query context, index segments and multi-record transactions; prototypes for segment vs. in-run index and for the pipeline model | ADRs accepted, prototypes measured |
| 2 | `MS-0037` | Type/value oracle, resource oracle, benchmark script, deterministic executor | Oracles run nightly and find the known defect classes in the old code |
| 3 | `MS-0038` | New query engine in slices, then switch and delete the old routes | Zero old-vs-new differences, PostgreSQL suites green, performance within 10%, less code than before |
| 4 | `MS-0039` | Index deltas in prepare, chunked transactions with spill, row locks | A 10M-row `UPDATE` commits; write throughput with full-text does not fall with text length |
| 5 | `MS-0040` | Bitmap, JSON, then full-text indexes as segments; delete the resident writer and sidecar lifecycle | Index-vs-scan oracle; recovery without full rebuild; `fts-probe` within 10% |
| 6 | `MS-0041` | Memory manager, evictable run metadata, out-of-row values, operator spill | Larger-than-memory oracle |

Query parallelism (`MS-0010`), new SQL features (`MS-0023`), server operations (`MS-0024`),
replication and format stability (`MS-0025`) follow step 6.

## 9. Risks

| Risk | Guard |
| --- | --- |
| Second-system effect delays the switch | The new engine ships today's SQL surface only; spill and parallelism come after the switch |
| Short queries get slower through a general plan | The plan cache is in the first slice and the performance gate applies from it |
| Two engines side by side | Only P0s are fixed in the old engine; slices have a defined end |
| PostgreSQL compatibility lost in the rewrite | The PostgreSQL suites gate every slice |
| Segments make facets slower | Signed deltas kept small by the merge policy (ADR-0083: one delta with 1 % of the rows costs 6–9 %); measured again in `MS-0040` with the real delta |
| A bypass returns under pressure | The AST is not exported and execution has one entry, so a bypass needs an interface change |
