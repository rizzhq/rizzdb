# Architecture review for P2 (HTAP e-shop goal)

An independent agent review of the P1 engine (2026-11-14), requested by the user before
planning P2. The reviewer read the code and documents (nothing built or run) and was given the
goal, not the authors' conclusions. Kept as written, with one correction marked; the
[P2 plan](p2-plan.md) builds on it.

**Goal given to the reviewer:** a database for an e-shop that is transactional and analytical
in one (HTAP): fast transactions (orders, stock, carts), excellent faceted search (counts per
brand/category/attribute under filters), fast analytics over orders. SQL, joins, more types,
unique and range indexes, a server mode and backups come later; first a refactoring plan.

## Verdict

The transactional core, durability protocol and test apparatus are a real foundation. The
query layer, the commit path's I/O structure, and the analytical and facet read paths are
prototype-grade and will not carry the goal. The P1 documents understate this in three ways:

- All latency figures are on `SimVfs`, so the commit numbers measure CPU only.
- V1's 41× is against a weak row path.
- The P2 candidate list does not mention the two biggest gaps: fsync inside the global commit
  mutex, and facets under filters not being expressible at all.

## 1. Solid foundation: keep

- **Test apparatus:** `tests/model`, the differentials, `SimVfs` crash at every operation, loom
  models, the work bound, the `Vfs`/`Clock`/`Executor` seams. The main asset; it makes every
  refactor safe. The reference authority stays as an oracle only.
- **MVCC core:** one sequencer, snapshot isolation with first-committer-wins, the recent-change
  table (`conflict.rs`) that validates without reading storage (which makes group commit and
  unique indexes cheap), the snapshot registry with two horizons.
- **Commit pipeline shape:** `prepare` (outside the section), `validate_and_assign`, `write`,
  `publish` — the seams are right; what runs under the mutex is wrong.
- **Logical WAL and recovery v2:** WAL format 2, manifest components with per-component
  `replay_from`; immutable runs plus a manifest make backups easy later.
- **LSM mechanics:** run format, Bloom filters, bounded-step leveled compaction, lock-free reads
  through one root swap.
- **Stable `RowId` and stable column ids** (ADR-0004, ADR-0020): what bitmaps and insert-ordered
  column blocks need.
- **Lock ranks and the lock-hold invariant** (ADR-0019).

## 2. Structural problems

- **P1 — fsync inside the global commit mutex.** `Txn::write` → `Durable::commit` →
  `WalWriter::write` calls `sync_data` under `EngineInner::commit`, which also applies the
  authorities, every synchronous representation and the subscriptions. One commit per fsync;
  the only real-disk run (Phase 10) gave ≈ 7 100 commits/s with a 92 % fsync share on a
  write-back device; an unfair `std::sync::Mutex` (4.3-s single `commit()` calls under
  saturation in Phase 10); checkpoint capture, index prune installs and generation swaps queue
  on it; `validate_and_assign` fuses "assigned", "durable" and "visible" (`commit_ts ==
  visible_ts + 1`), which group commit must separate into three watermarks.
- **P2 — `EngineInner` is a god object:** `lib.rs` 4 116 lines, ≈ 45 fields: DDL, checkpoint
  capture and install, task scheduling, retention, ≈ 50 test hooks; `EngineConfig` mixes tuning
  and fault injection.
- **P3 — `Authority` is too wide and leaks:** ≈ 30 methods across reads, apply, GC, the
  checkpoint protocol and test probes; bypassed by `lsm_tables` / `admit_lsm_write`; reads are
  row-at-a-time `Arc<[Value]>` or whole `Vec`s (no multi-get, iterator or projection);
  `Store::apply_commit` calls `apply` on every table for every commit (O(tables)).
- **P4 — two column stacks:** `rizzdb-column` (segments, delta log, generations: resident
  projections and the LSM memtable) and `colblock.rs` (on-disk PAX blocks): two encodings, two
  zone-map implementations, two scan paths. Projections are resident, 145 B/row, rewritten
  whole at checkpoints (the cause of the 58× write amplification at 100 commits/s).
- **P5 — the column scan is not an analytical scan:** a per-row k-way merge over all sources
  building a `Vec<Value>` per row; blocks of ≤ 1 024 entries (*correction:* the byte target is
  16 KiB, `column_block_bytes`, not 4 KiB); zone-excluded blocks still merge; no compression
  beyond FOR and dictionary; no late materialization; `scan_table_columns` copies everything
  into one `Batch`, and `Reader` returns only complete batches.
- **P6 — facets do not meet the goal:** single-column equality indexes; the planner uses at
  most one index (no intersection); `facet_counts(i)` takes no filter, so counts under filters
  cannot be expressed; `IndexWriter::apply_mutation` puts a row into the dirty set on every
  mutation even when the indexed value is unchanged (a stock or price update dirties the row
  in every facet index; each dirty candidate costs an `authority.get`, 9–36 µs on LSM); index
  roots are path-copied `PMap<Value, PBitmap>` in the commit section.
- **P7 — data-model limits baked in widely:** single-column primary key; `PartitionId::ZERO`
  in 94 non-test places; `Value` dispatched separately in ≈ 8 places (row codec, `colblock`,
  segments, `ColumnVec`, kernels, `ValueCodes`, key encoding); `update` logs a full row image
  (a stock decrement rewrites the whole product row, JSON included).
- **P8 — the query layer** is a rule-based single-table prototype: one `Scan` plus a residual,
  no operator tree.
- **P9 — manifest and checkpoint costs:** `Checkpointer::install` lists the directory, rewrites
  the full manifest, syncs file and directory, under one global mutex for every flush and
  compaction of every table (O(total runs) per install); time-driven checkpoint cadence.
- **P10 — LSM read path:** `Block::decode` decodes every entry eagerly; a primary-key read is
  two tree traversals; `scan_key_range` does one row-tree point lookup per key; the key tree is
  ≈ 50 % of run bytes.
- **P11 — server and backup blockers:** `Txn<'e>` borrows the engine (no owned sessions); `Vfs`
  is one flat directory with no lock file and no link or copy primitive.
- **P12 — legacy weight:** format 1 WAL and manifest, the P0 checkpoint upgrade path,
  `MirroredDurable`, full-state `.tbl` checkpoints (≈ 120 sites) in a prototype with no users.

## 3. Design decisions

| Decision | View | Instead |
| --- | --- | --- |
| Separate row tree and key tree | Agree, generalize | Keep the `RowId` indirection; make the key tree the first instance of a general ordered secondary index (encoded key → `RowId`): unique (through the conflict table), range and composite from one mechanism; a batched sorted `multi_get`; a PK-clustered layout for hot tables only if measurement asks |
| Column-primary as column-format LSM blocks | Agree with the architecture, not the implementation | Large row groups at L1 and below; a no-merge fast path for blocks no source overlaps whose versions are all below the snapshot; vectorized typed decoding |
| Synchronous maintenance in the commit section | Split | Bitmaps synchronous but applied after the WAL enqueue, not under the fsync; column projections retired (redundant with columnar table scans), or rebuilt later as on-disk column-format secondary LSMs |
| Resident representations | Per table | Resident bitmaps fine for a catalog; orders get on-disk ordered secondary indexes |
| Commit path without group commit | Disagree | Short lock for validate, assign, WAL-buffer append and memtable apply; a leader fsyncs the batch; visibility in timestamp order after durability; per-transaction durability mode; a fair queue |
| `Authority` | Keep the idea, narrow it | `TableReader` (get, multi-get, iterators, column scan), `ApplySink`, `DurableComponent`, `Gc`; test probes in a test-only trait |

## 4. Keep, refactor or rebuild

| Subsystem | Verdict | Size |
| --- | --- | --- |
| Model, differentials, `SimVfs`, crash loops | Keep, extend per feature | S per feature |
| `rizzdb-core` types and schema | Refactor (composite keys, one type dispatch, key encoding; `Query` out) | M |
| `rizzdb-log` WAL and recovery | Keep; batched sync; delete format 1 and upgrades | M |
| `rizzdb-log` manifest and checkpointer | Refactor (edit log, no listing per install, change-driven cadence) | M |
| `rizzdb-lsm` runs and compaction | Keep; lazy decode, column block v2, compression | M–L |
| `rizzdb-txn` commit path | Rebuild in place (group commit, three watermarks) | L |
| `rizzdb-txn` `lib.rs` | Split | M |
| `Authority` and `lsm.rs` | Refactor (narrow traits, streaming and batched reads, key tree as secondary index) | L |
| Bitmap index | Refactor (intersection, filtered counts, dirty only on change) | L |
| Projections and `rizzdb-column` | Retire as resident structures; keep the memtable delta log; merge codecs into `colblock` | L (mostly deletion) |
| `rizzdb-query` | Rebuild (logical plan, operator tree, joins, streaming); evaluate DataFusion/Arrow first | XL |
| `rizzdb-bench` | Keep; add the e-shop workload | M |

## 5. Sequence proposed

0. Measure on an honest-fsync NVMe first and write an e-shop benchmark with target numbers.
1. Split `lib.rs`; delete format 1 and upgrade paths.
2. Commit pipeline with group commit and three watermarks.
3. Narrow `Authority`; iterators, `multi_get`; catalog snapshot as an `Arc` swap.
4. Types and keys: order-preserving encoded keys, composite PK, decimal/date/timestamp through
   one dispatch point, partial-column updates.
5. Ordered secondary indexes (generalized key tree), unique, range.
6. Facets: dirty only on change, bitmap AND/OR, filtered counts, planner intersection.
7. Column format v2 and vectorized scan; retire resident projections.
8. New query crate (logical plan, streaming operators, hash join, then SQL).
9. Operations: manifest edit log, change-driven checkpoints, directory lock, owned sessions,
   backup, server mode.

**Confidence (the reviewer's):** confident on P1–P3, P6, P8, P9 as code facts, the keep list,
and that group commit and the query rebuild are unavoidable; moderately confident on retiring
resident projections and generalizing the key tree; guessing on every speed-up magnitude,
whether hot OLTP tables need a PK-clustered layout, and whether DataFusion fits the snapshot
and coverage model. Not reviewed in depth: `handover.rs`, `persist.rs`, `loaded.rs`,
recovery internals, the compaction picker.
