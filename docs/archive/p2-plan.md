# P2 plan — refactoring toward an HTAP e-shop engine

- **Status:** Approved (2026-11-14, decisions D1–D5 by the user). Phase numbering continues P1's.
  **P2 is done** (2026-11-24): Phases 18–27 are closed, and Phase 27 measured all seven exit
  criteria as met, criterion 7 with a proxy and a restatement accepted at the joint review
  ([findings](experiments/p2-findings.md)). The joint review was held on
  2026-11-26 ([review brief](p2-review-brief.md), [decision log](p2-decision-log.md) rows
  48–65); the consolidation milestone that followed is [P3](p3-plan.md).
- **Inputs:** [P1 findings](experiments/p1-findings.md), [P1 review brief](p1-review-brief.md),
  the independent [architecture review](p2-architecture-review.md) (problems P1–P12 below refer to
  it).

## Goal

The target use is the database of an e-shop, transactional and analytical in one:

- **Transactions:** orders, stock decrements, carts, payments. These need short, durable commits
  at high concurrency, unique constraints, and range reads over orders by customer and time.
- **Facets:** catalog search with counts per brand, category, parameter and price band, all
  under the user's current filters, refreshed as stock and price change.
- **Analytics:** aggregates over orders and order lines, such as revenue per day, category or
  customer, read from the same snapshot as the transactions.

P2 **restructures the engine** so that this workload is expressible and measured. It adds the
features the workload cannot do without: composite keys, more types, ordered indexes and
filtered facets. SQL, joins, a server mode and backups follow in P3 on top of the result.

## Principles

- **Evolve, do not rewrite.** The model, the differentials, the `SimVfs` crash loops, loom, the
  work bound, the MVCC core, WAL v2, recovery v2 and the LSM mechanics stay. They are the safety
  net for everything below.
- **Measure on real hardware before and after.** Phase 18 sets the baseline and the targets.
  Every later phase reports the e-shop benchmark against them.
- **Delete before adding.** There are no users and no data to keep. Format 1, the P0 upgrade
  path and the full-state checkpoints go, and one storage remains a reference oracle used only
  by tests. (decision D2)
- The development process is unchanged: a spec per phase, review rounds and the definition of
  done.

## P2 exit criteria (targets are set by Phase 18)

Targets set by Phase 18 (2026-11-15, by the spec's target rules; [results](experiments/phase-18-results.md#p2-targets-the-specs-target-rules-applied)):
criterion 1 ≥ 72 commits/s closed loop on NVMe and checkout p99 ≤ 10 ms at 50 % load;
criterion 2 ≥ 4× on NVMe and pd, no `commit()` > 100 ms; criterion 3 filtered facet p99
≤ 338 ms as one engine call, price/stock leaves five facets clean; criterion 4 Q2/Q3 warm
≤ 3 × DuckDB (1 thread) at 10 M lines; criterion 6 ≤ 10× WAL-only at 100 commits/s.

1. **E-shop benchmark** (Phase 18) on the decision-grade host. The commit throughput and p99
   targets are met with the fsync honest and the default durability mode.
2. **Group commit:** throughput scales with concurrent committers, at least 4× from W = 1 to
   W = 16 on that host's device, with no single `commit()` above a bound under saturation.
3. **Facets under filters:** counts for N facet indexes under a conjunction of filters are within
   the target at the catalog size. A stock or price update does not dirty unrelated facets.
4. **Analytics:** a column scan with aggregate on 10–50 M order lines is within a factor
   (target) of DuckDB on the same host.
5. **Composite PK, unique and range secondary indexes, decimal/date/timestamp:** covered by the
   model and the differentials. The crash loop covers them and DDL.
6. **Write amplification follows change at every rate in the benchmark,** including low rates.
   This closes P1's open item.
7. **No regression:** P1 criteria 1, 3, 4, 6 and 8 still hold. Criterion 2 (larger than memory)
   holds for order tables with secondary indexes.

## Phases

| # | Phase | Size | Depends on | Problems | Status |
| --- | --- | --- | --- | --- | --- |
| 18 | Real-disk baseline and e-shop benchmark | M | — | measurement | Done (2026-11-15) |
| 19 | Engine decomposition and legacy removal | M | 18 (baseline) | P2, P12, part of P3 | Done (2026-11-15) |
| 20 | Commit pipeline: group commit, three watermarks | L | 19 | P1 | Done (2026-11-15) |
| 21 | Narrow `Authority`; streaming and batched reads | L | 19 | P3, P10 | Done (2026-11-16) |
| 22 | Keys and types | L | 21 | P7 | Done (2026-11-17) |
| 23 | Ordered secondary indexes | L | 22 | P6 (unique, range) | Done (2026-11-18) |
| 24 | Facets v2: dirty on change, filtered counts, bitmap selection | L | 20, 22 | P6 | Done (2026-11-18) |
| 24b | Facet indexes over several columns, numeric bands | above L (not split) | 24 | P6 | Done (2026-11-19) |
| 25 | Column format v2 and vectorized scan; projections retired | L | 21 | P4, P5 | Done (2026-11-22) |
| 26 | Operations base | M | 20 | P9, P11 | Done (2026-11-24) |
| 27 | P2 measurements and review | M | all | — | Done (2026-11-24) |

20 and 21 can run in either order once 19 is done; 23, 24 and 25 are independent of each
other, and 24b follows 24. The order in the table is the default.

### Phase 18 — real-disk baseline and e-shop benchmark

- **Measurement host** (see [below](#measurement-environment)), with a runner script. It
  builds from a commit, runs a named suite and writes results with host metadata (CPU, device
  model, kernel, file system, mount options) to `docs/experiments/hosts/` and the bucket.
- **Baseline on `StdVfs`:**
  - `commit-disk` at W = 1, 2, 4, 8, 16;
  - the L1 latency run;
  - 600-s write amplification, LSM and column, with the cost of each manifest install;
  - LSM reads at 4× the memory budget;
  - recovery time and RSS.
- **`rizzdb-bench eshop`:** a defined schema with products (≈ 20 attributes, JSON),
  stock, customers, orders, order lines and carts. The workload mix is:
  - checkout, a multi-row transaction with stock decrement and an order insert;
  - cart updates;
  - price and stock changes at a set rate;
  - catalog facet queries under filters;
  - order history by customer;
  - analytics over order lines.

  Where the current API cannot express an operation (filtered facets, composite keys), the
  benchmark emulates it and records the emulation.
- **DuckDB comparison** for the analytics queries on the same data (`refs/duckdb`, CLI).
- **Targets:** the exit criteria above become numbers in the spec, from the baseline and the
  device's raw fsync rate (`fio`).

### Phase 19 — engine decomposition and legacy removal

- **Split `lib.rs`:** DDL, checkpoint capture and install, task scheduling, retention and
  catalog each become their own module behind narrow internal types.
- **Separate configuration:** `EngineConfig` keeps tuning only. Fault injection and test hooks
  move to a `#[cfg(any(test, feature = "testing"))]` hook set.
- **Delete the legacy:** WAL and manifest format 1, the P0 checkpoint upgrade,
  `MirroredDurable` and full-state `.tbl` checkpoints. The reference authority stays an
  in-memory oracle for the differentials.
- **Catalog:** a catalog snapshot as one `Arc` swap, read without the commit lock.
- **Behaviour unchanged:** the full definition of done passes, plus the baseline benchmark
  within noise.

### Phase 20 — commit pipeline

- **Section work:** the section does only validate, assign, append to the WAL buffer and apply
  to the memtable.
- **Group commit:** a leader fsyncs a batch, and visibility is published in timestamp order
  after durability. There are three watermarks: assigned, durable and visible. An ADR replaces
  the `commit_ts == visible_ts + 1` invariant.
- **Durability modes per transaction:** `Sync` (default), `Async` (visible before durable,
  bounded loss), and `None` for carts if wanted.
- **Representations and subscriptions:** applied after the WAL enqueue and before visibility,
  so coverage of fresh snapshots is kept.
- **Fair admission:** a ticket queue, with no unbounded waiter.
- **Model and verification:** the model gains the watermarks. The crash loop crashes between
  durable and visible. Loom covers the leader handover.

### Phase 21 — narrow `Authority`, streaming and batched reads

- **Split `Authority`:** into `TableReader` (`get`, `multi_get`, iterators over key and `RowId`
  ranges with projection, column scan), `ApplySink`, `DurableComponent` and `Gc`. Test probes go
  in a test-only trait. The `lsm_tables` bypasses are removed.
- **Commit apply:** applies only to the tables a commit touched.
- **LSM read path:**
  - lazy block decoding;
  - a sorted batched `multi_get`;
  - `scan_key_range` without per-key row-tree lookups;
  - `read_at` into caller buffers.
- **Streaming results:** `scan_table_columns` and the `Reader` stream batches.

### Phase 22 — keys and types

- **Keys:** an order-preserving key encoding (memcomparable), composite primary keys, and the
  partition id removed from the public API until partitions exist.
- **Types:** `Decimal(p, s)`, `Date` and `Timestamp`, through one type-dispatch point (codec,
  column block, kernels, key encoding).
- **Partial-column updates:** updates log only the changed columns, so a stock decrement does
  not rewrite the product row. The WAL record changes and an ADR covers it.

### Phase 23 — ordered secondary indexes

- **One mechanism:** the key tree becomes the first instance of a general ordered secondary
  index (encoded key → `RowId`), persisted as LSM runs, larger than memory.
- **Kinds:** unique (enforced through the conflict table), range, composite and covering
  columns (optional, decided in the spec).
- **DDL and coverage:** `CREATE INDEX` / `DROP INDEX` with a backfill, and `DROP PROJECTION`.
  The model, the differentials and the crash loop cover them.

### Phase 24 — facets v2

- **Dirty only on change:** dirty only when an indexed value changes (`apply_mutation`).
  Phase 22 already skips an index for a partial-column update (patch) that does not name its
  column; this phase's value comparison subsumes that rule (it covers patches and full-row
  updates alike), so the patch-only skip can be folded into it.
- **Filtered counts:** facet counts under a filter expression, using bitmap AND/OR across
  indexes, with the selected facet's own filter excluded (the standard "disjunctive facet"
  semantics).
- **Planner:** intersects indexes and chooses between index and column scan by estimated
  selectivity (this answers V3).
- **Representations:** off the commit section's path copy where measurement shows it matters
  (the spec measures the section's index work per commit and moves nothing).
- **Split (2026-11-18):** multi-column definitions and numeric bands moved to Phase 24b, so
  Phase 24 stays within L ([spec](phases/phase-24-facets-v2.md#deferred-to-phase-24b)).

### Phase 24b — facet indexes over several columns, numeric bands

- **Multi-column definitions:** a facet index over several columns, one root and one writer,
  one dirty set per column.
- **Numeric bands:** price range buckets and "in stock" as bands of a stored column, compared
  by band under Phase 24's dirty-on-change rule; the e-shop's in-stock selection.
- **Format:** the catalog record and the index file carry the columns and bands (a new format
  generation).
- Scope and carried rules are listed in the Phase 24 spec's "Deferred to Phase 24b"; 24b gets
  its own spec, ADR and measurement after Phase 24 closes.
- **Size (2026-11-18, spec draft):** above L, about 10 200–12 100 inserted lines estimated; not
  split, so one pre/post measurement is kept (a second pair would cost about $3). A
  projected-total cut rule after the prune item may move multi-column support to a later phase,
  with bands shipping on single-column indexes. Scope unchanged.
  [Spec](phases/phase-24b-multi-column-facets-and-bands.md), ADR-0033 (Accepted); decision log row 24.

### Phase 25 — column format v2, vectorized scan, projections retired

- **Format:** large row groups at L1 and below, typed vectors with compression (FOR, dictionary,
  RLE, bit-packing), and one encoding shared by the memtable flush and the runs.
- **Scan:**
  - a no-merge fast path for blocks with no overlapping source and all versions below the
    snapshot;
  - zone-excluded blocks skipped before the merge;
  - late materialization;
  - vectorized filters and aggregates over typed vectors.
- **Projections retired:** resident projections go, replaced by column-primary tables plus
  secondary indexes (decision D4), unless Phase 18 shows a workload that needs them. The
  resident structures of `rizzdb-column` are deleted, and the memtable delta log stays.

### Phase 26 — operations base

- **Manifest:** an edit log, with no directory listing per install. Checkpoints and
  representation rewrites are driven by change volume (this closes criterion 5's rate
  dependence with Phase 25).
- **Directory lock:** a lock file in the `Vfs`.
- **Owned sessions:** a `Session` / owned `Txn` that does not borrow the engine.
- **Online backup:** immutable runs, a manifest snapshot and a WAL tail, with a link or copy
  primitive in the `Vfs`.

### Phase 27 — P2 measurements and review

- **Measurements:** the e-shop benchmark and the P1 measurements on the decision-grade host,
  three runs each for the criteria.
- **Records:** the findings and the review brief.
- Done 2026-11-24 ([spec](phases/phase-27-p2-measurements.md),
  [results](experiments/phase-27-results.md)): the bounded Q3 item brought Q3 from 3.16 × to
  2.37 × DuckDB; every P2 criterion met on `p27-p2-1..3` at `556a9e3`, criterion 7 with a proxy and a
  restatement accepted at the joint review; [findings](experiments/p2-findings.md),
  [review brief](p2-review-brief.md), [P3 plan draft](p3-plan.md). **P2 is ready for the joint
  review.**

### Later (P3)

- **Query engine:** a logical plan, streaming operators, hash join, then SQL. Our own design, inspired
  by DataFusion, Arrow and DuckDB, with a design and performance comparison against them
  (decision D3).
- **Server and protocol:** a server mode with a network protocol (possibly the PostgreSQL wire
  protocol).
- **Replication.**
- **Partitions.**

## Measurement environment

Every P0/P1 figure ran on a 4-core cloud VM, almost all on `SimVfs`. For P2 the decision-grade
host is **a cloud VM with a local NVMe SSD, created per run and deleted after**:

- **Machine:** `c3-standard-4-lssd` as a Spot VM (4 vCPU, 16 GB, Titanium local NVMe), with a
  `pd-balanced` volume for comparison with network block storage; set up in
  [bench-gcp.md](../bench-gcp.md). Larger machines for scaling tests (Phases 20 and 27) only after
  a discussion with the user; no ARM run (the user, 2026-11-14).
- **Run flow:**
  1. A startup script clones a given commit, builds release binaries and runs the suite.
  2. The results and host metadata go to a Cloud Storage bucket.
  3. The VM shuts itself down and is then deleted.

  No SSH is needed: this session starts the VM and reads the bucket through `gcloud`/`gsutil`.
- **Cost:** about $0.10–0.30 per run; Phase 18 about $1–3.
- **Hardware tiers:** local NVMe in the cloud has honest, fast fsync (no power-loss write-back
  cache to lie about). Consumer SSDs have slow honest fsync (milliseconds), and enterprise SSDs
  with power-loss protection are in the tens of µs. The plan reports the device's raw `fio`
  fsync rate next to every commit figure, so results transfer between hosts.
- **Alternative:** a physical machine of the user's, reached through Remote Control or a
  self-hosted runner. This is better for repeatability (no noisy neighbours), but only if its
  disk matches production.

## Decisions (the user, 2026-11-14)

- **D1 — measurement host:** a new, separate GCP project (`rizzdb-bench`), used only for RizzDB
  measurements and linked to the user's existing billing account. It has a dedicated service
  account with Compute and Storage rights in that project only, and a budget alert.
- **D2 — compatibility:** not kept. P0 and format 1 compatibility and the full-state
  checkpoints are deleted (Phase 19).
- **D3 — query engine (P3):** the goal is partly educational. The design is our own, inspired by
  DataFusion, Arrow and DuckDB rather than built on them. P3 includes a comparison of design and
  performance against them.
- **D4 — resident projections:** retired if the Phase 18 and Phase 25 measurements support it.
- **D5 — scope:** approved. P2 covers the refactoring and the workload's necessary features;
  SQL, joins and the server are P3.

## Differences from the architecture review

- **Measurement first,** as the review proposes. It also builds the benchmark, so later phases
  have targets rather than guesses.
- **The query rebuild moves to P3.** P2 makes the engine able to answer the e-shop's operations
  through the API. Building a SQL layer before the read API (Phase 21) and the indexes
  (Phase 23) settle would mean rebuilding it twice.
- **Order of 23–25:** facets (24) before the column format (25), because faceted search is the
  use case's distinctive requirement and its gaps are expressiveness, not speed.
