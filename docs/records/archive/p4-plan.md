# P4 plan — query engine and server (superseded)

> **Superseded (2026-11-30):** Replaced by the high-level living [roadmap](../roadmap.md), from
> which work is picked one phase at a time instead of locking in P4/P5 milestones up front. Kept
> here for historical links from the decision log and review triage.

- **Status:** Superseded draft (originally 2026-11-24).
- **Renumbered on 2026-11-26** (P2 decision log row 66): this was the P3 plan with Phases 28–35.
  A consolidation milestone was inserted before it as [P3](p3-plan.md) (Phases 28–30), so this
  plan is now P4 with Phases 31–38, and replication and partitions are P5. Documents written
  before that date (P2 specs, ADRs, findings, the review brief, decision log rows 1–65 and the
  reviews in `docs/reviews/`) say "P3" and "Phase 28–35" for what is here P4 and Phase 31–38;
  they are not rewritten.
- **Inputs:** [P2 plan](p2-plan.md) (its "Later (P3)" list and decision D3),
  [P2 findings](experiments/p2-findings.md), [P2 review brief](p2-review-brief.md) (its "Open P3
  items"), [P2 decision log](p2-decision-log.md) (rows 14, 16, 18, 23, 28(f), 30(a), 33(d), 37(d),
  42(b), 43(c), 43(e), 46(d)), [Phase 27 results](experiments/phase-27-results.md).

## Goal

P2 made the e-shop workload expressible and measured through the engine's API: every P2 exit
criterion is met on the decision-grade host, criterion 7 with a proxy and a restatement accepted at the joint review
([findings](experiments/p2-findings.md#p2-exit-criteria)). P4 makes that engine usable as a
database:

- **A query engine of our own** (decision D3): a logical plan, streaming operators, hash join,
  then SQL, designed with DataFusion, Arrow and DuckDB as references and compared against them in
  design and performance. The goal is partly educational, so the design is ours rather than built
  on those systems.
- **A server mode** with a network protocol on top of the owned sessions of Phase 26.
- **The open P2 items** (liveness and resource bounds, the row build, the planner's fixed cost)
  closed in the phases where their code is touched anyway.

## Principles

- **The P2 safety net stays:** the model, the differentials, the `SimVfs` crash loops, loom, the
  work bound and the e-shop benchmark. Every new layer gets a differential against the model (and
  for SQL, against DuckDB's results on the same data, as criterion 4 already does).
- **Measure on the same host before and after,** with targets fixed before the data (P2 row 6).
  The first phase sets P4's baseline and the targets; later phases report against them.
- **Order follows D3 and the P2 plan:** query engine first, then server and protocol. Replication
  and partitions move to P5 (the user at the joint review, P2 row 63; [Later (P5)](#later-p5)).
- **The development process** is the one revised on 2026-11-26
  ([process](../development-process.md)): every phase delegated, short specs with phase logs, a
  two-tier definition of done, the phase-close report.

## P4 exit criteria (proposals; targets set by the baseline phase)

1. **Query engine:** the e-shop's queries, including joins of orders, order lines, products and
   customers, run as logical plans through streaming operators and a hash join, with results
   equal to the model's and to DuckDB's on the same data.
2. **SQL:** a defined subset (queries with filters, grouping, ordering, limits and inner and outer
   joins; `INSERT`, `UPDATE`, `DELETE`; the DDL of tables and indexes; transactions) passes a
   `sqllogictest`-style corpus and the model differentials.
3. **Analytics:** Q1–Q3 and the new join queries through SQL within a factor of DuckDB on the same
   host (proposal: keep P2's ≤ 3 × at one thread for Q2 and Q3 at 10 M and 50 M, and add the joins
   with a factor the baseline sets); a DataFusion figure reported beside it.
4. **Light queries pay no fixed cost:** order history and point reads through the query engine
   within a factor of the direct API path (closes rows 18 and 23); the row build of keyed and
   range reads meets the gates Phases 21 and 22 missed (closes rows 14(a), 16, 28(f)).
5. **Server:** the e-shop benchmark through the server and its protocol meets P2 criterion 1's
   targets, or targets the baseline phase sets for the network path.
6. **Open P2 items closed:** each item [below](#open-p2-items-placed-in-phases) has a bound or a
   mechanism with a test that would fail without it.
7. **No regression:** P2 criteria 1–7 still hold with their P2 gates.

## Phases

| # | Phase | Size | Depends on | Closes |
| --- | --- | --- | --- | --- |
| 31 | P4 baseline and query benchmark | M | — | measurement; orders-shaped larger-than-memory run |
| 32 | Engine bounds | M | 31 | rows 33(d), 37(d), 42(b) |
| 33 | Logical plan and streaming operators | L | 31 | rows 18, 23 (planner fixed cost); row 30(a) |
| 34 | Read path: the row build and point reads | M | 33 | rows 14(a), 16, 28(f), 43(c) |
| 35 | Hash join | L | 33 | — |
| 36 | SQL frontend | L | 33, 35 | M7's SQL half |
| 37 | Server and protocol | L | 36 | M7's server half |
| 38 | P4 measurements, comparison and review | M | all | — |

32 can run before or after 33; 34 and 35 are independent once 33 is done.

### Phase 31 — P4 baseline and query benchmark

- **Baseline:** the P2 engine at its close (`556a9e3`'s engine) on the same host, so P4 starts
  from a measured state, as Phase 18 did for P2.
- **Benchmark:** the e-shop gains join queries (order lines with products by category, orders
  with customers by period, top products) and SQL-shaped light queries (history, point reads),
  expressed through the API or emulated where the API cannot, and named as emulations (as P2
  row 2).
- **Comparison harness:** DuckDB 1.1.3 as in P2 (one thread; multi-thread reported), DataFusion
  through its CLI at a pinned version, on the same data files.
- **Orders-shaped larger-than-memory run:** replaces criterion 7's proxy (decision 16; estimated
  ≈ 150–250 bench lines, P2 row 44(c)).
- **Half-load checkout tail** (P2 rows 46(d), 52, 53): checkout p99.9 38–87 ms and max
  179–193 ms against a p99 of ≈ 4.5 ms in `p27-p2-1..3` (service time, not queueing). Phase 31
  explains it: the half-load run under Phase 18's protocol and again with the production
  configuration (executor and WAL preallocation), with the slow operations attributed (inline
  maintenance, conflict retries or the unpaced analytics). A fix that the cause needs is a work
  item of Phase 31 or a named item of a later phase.
- **Targets:** fixed in the spec before the runs (P2 row 6).

### Phase 32 — engine bounds

Three of the four engine items the P2 review brief lists as liveness and resource bounds. They
come before the server, which runs one engine for a long time and takes many backups. The fourth,
settle points and a close that settles, moved to [P3 Phase 30b](p3-plan.md) (P2 row 69).

- **LSM open-fd bound** (row 33(d)): one fd per run, ≈ 24 per million lines; the 50 M load needs
  a raised `ulimit -n`. An fd cache or coalescing small runs during trivial moves; needs an ADR.
- **Index-attach catch-up bound** (row 37(d)): the handover bounds rounds, not work, so one
  `maintain()` call can run for minutes under write saturation; bound it by time or queued work,
  then finish under the handover's blocking step.
- **WAL tail trim of exported backups** (row 42(b)): one preallocated 4 MiB segment per backup
  without a checkpoint (111 → 190 MB over 20 backups locally); trim a sealed segment to its last
  frame.

### Phase 33 — logical plan and streaming operators

- **Logical plan:** a logical IR (scan, filter, project, aggregate, sort, limit, later join) with
  types and a rule-based rewrite stage; the access-path choice of Phases 24–25 (index, bitmap,
  column scan by selectivity) becomes a physical planning step.
- **Streaming operators:** physical operators over the typed column batches of Phase 25,
  streaming from `TableReader` (Phase 21). Whether operators pull (DataFusion's streams) or are
  pushed into pipelines (DuckDB) is the spec's design question, compared in the spec.
- **The planner's fixed cost** (rows 18, 23): light queries (a customer's history, a point read)
  must not pay for plan construction they do not need; the spec sets a per-query fixed-cost gate.
- **Encoded-data filters** (row 30(a)): RLE and the per-entry DICT `select`, cut from Phase 25,
  are candidates where a P4 query filters on such columns; included only if the baseline shows
  a query that needs them.
- **Access-path choice by cost** (P2 rows 33(c), 34(b), 40(c), 59): the planner chooses between
  a bitmap lookup and a column scan by a cost model, not the fixed fraction
  `BITMAP_MAX_FRACTION_COLUMN` = 0.35; the 50 % column lookup (1.44 × and 1.55 × the fastest
  path, against ≤ 1.25 ×) is its test case.
- **Typed MIN/MAX kernel** (row 30(a); P2 row 58): cut from Phase 25's A9 with its Fx-map
  fallback; it comes with the P4 aggregate operators, since MIN and MAX are common there.

### Phase 34 — read path: the row build and point reads

- **Row build** (rows 14(a), 16, 28(f)): keyed and range reads materialize rows per key; Phase
  21's warm key range of 100 (0.82 × pre against a 0.5 × gate) and Phase 22's point by key
  (1.09 × cold, 1.22 × warm) missed and were carried. Build rows straight into the operators'
  batches.
- **Point-read memtable bound** (row 43(c)): point read p50 1.261 × with Phase 26's ≈ 20 × larger
  memtables; a bound for point reads or a faster large-memtable lookup.
- **Column-primary point by key** (row 43(b); P2 row 61): warm 1.114 × against ≤ 1.1 × in
  Phase 26, on a baseline that read 5.01 or 6.92 blocks per op across runs; measured here with
  a baseline whose blocks per op are stable.

### Phase 35 — hash join

- **Hash join** (inner, left, semi and anti) with a build side under the engine's memory budget;
  whether it spills in P4 is an [open question](#open-questions).
- **Join planning:** build-side choice and a join order for the benchmark's three-way joins by
  estimated cardinality; which statistics feed the estimate is the spec's question.
- **Differentials:** joins against the model and against DuckDB's results.

### Phase 36 — SQL frontend

- **Parser, binder and types:** SQL text → AST → bound logical plan, with the type rules of
  `Decimal`, `Date` and `Timestamp` from Phase 22. Whether the parser is our own or the
  `sqlparser` crate DataFusion uses is an [open question](#open-questions).
- **Statements:** the subset of criterion 2; transactions map to the owned sessions of Phase 26.
- **Coverage:** a `sqllogictest`-style corpus (DataFusion's `sqllogictest` and SQLite's tests as
  references, [references.md](../references.md)); SQL histories in the model differentials.

### Phase 37 — server and protocol

- **Facade crate:** an embedding crate (`rizzdb`) that hides the engine's internals, built here
  with the server's session API (P2 row 71).
- **Server mode:** a standalone process serving one engine, sessions per connection, clean close
  (P3 Phase 30b's settle points), backup through the server (Phase 26). `Session::read_at` and
  `Session::sync`, cut in P2 (row 41; P2 row 60), come back here, where the session API is
  needed.
- **Protocol:** possibly the PostgreSQL wire protocol (P2 plan); the subset and the
  authentication are [open questions](#open-questions).
- **Measurement:** the e-shop through the server, including the half-load checkout tail that
  Phase 31 explained (P2 row 53).

### Phase 38 — P4 measurements, comparison and review

- **Measurements:** every P4 criterion on the decision-grade host, three runs at one commit (P2
  Phase 27 decision 3), plus P2's criteria for criterion 7.
- **Comparison (D3):** a design comparison of the logical plan, operators, join and SQL layers
  against DataFusion, Arrow and DuckDB, and the performance comparison of criterion 3.
- **Records:** P4 findings and review brief, as Phase 27.

## Open P2 items placed in phases

| Item | From | Phase |
| --- | --- | --- |
| LSM open-fd bound (needs an ADR) | row 33(d) | 32 |
| Index-attach catch-up bound | row 37(d) | 32 |
| WAL tail trim of exported backups | row 42(b) | 32 |
| Settle points: `CompactStep::Busy`, close abandoning a multi-step compaction | row 43(e) | P3 Phase 30b |
| Point-read memtable bound | row 43(c) | 34 |
| Row build of keyed and range reads; point by key | rows 14(a), 16, 28(f) | 34 |
| Query layer's fixed cost (paced history p50 2.15 ×) | rows 18, 23 | 33 |
| RLE and the per-entry DICT `select` (cut from Phase 25) | row 30(a) | 33, if a query needs them |
| Typed MIN/MAX kernel (cut from Phase 25) | rows 30(a), 58 | 33, with the aggregate operators |
| Automatic choice at the 50 % column lookup (1.44–1.55 ×) | rows 33(c), 34(b), 40(c), 59 | 33, access-path choice by cost |
| Half-load checkout tail (reported, not a miss) | rows 46(d), 52, 53 | 31 (explained, with the production configuration) |
| Orders-shaped larger-than-memory run (criterion 7's proxy) | decision 16, row 44(c) | 31 |

Known limits that are not placed (P2 findings, "Known limits, not gated"): adversarial
flush-size streams (row 39(b)), group fragmentation after `ADD COLUMN` (row 29(d)) and the hard
links cut from backup (row 41).

## P2 misses and limits P4 is expected to close

- **The row build** (rows 14(a), 16, 28(f)): carried from Phase 21 through Phases 23 and 25.
  Phase 34.
- **The planner's fixed cost** (rows 18, 23): the light history's p50 at 2.15 × pre service time.
  Phase 33.
- **The 50 M figures:** criterion 4 is met at 50 M (Q2 2.84 ×, Q3 2.43 ×; Q2 2.86 × in one run),
  but Q2's margin is thin, the load needs a raised `ulimit -n` (row 33(d)) and the loader peaked
  at 8.8 GB RSS (row 33(d)). Phases 32 and 33; criterion 3 keeps the 50 M line.
- **Q3 is not open:** 27a/2 closed it (2.37 × at 10 M, 2.43 × at 50 M, `p27-p2-1..3`; rows 34(a),
  40(a) closed).
- **The proxy and the narrowing** of P2 criteria 6 and 7: the orders-shaped run (Phase 31) replaces
  the proxy; whether P4 also gates P1's time-based write-amplification protocol (15.47 × with
  debt, reported only, row 38) is an [open question](#open-questions).

## Measurement environment

Unchanged from [P2](p2-plan.md#measurement-environment): GCE `c3-standard-4-lssd` Spot (4 vCPU,
16 GB, local NVMe, a `pd-balanced` volume), created per run through the bench gateway (P2 row 1;
[bench-gcp.md](../bench-gcp.md)), one VM at a time, the kernel recorded per run. DuckDB stays at
1.1.3 so P2's figures remain comparable; DataFusion is pinned in Phase 31. P2's statistic applies:
the median of three runs at one commit, bound gates in every run, ratio gates within a run
(Phase 27 decision 3).

- **Larger machines** (for parallel operators or the server under more clients) only after a
  discussion with the user, as in P2.

## Budget

P2's spend from billing is 127.50 Kč (≈ $5.6) for all of P2, under the user's ≈ $20 limit
([brief](p2-review-brief.md#spend)); the estimate had been ≈ $6.7–10.8, so P4 estimates should
use ≈ $0.11 per machine-hour of Compute plus the fixed services.
**Decided (P2 row 65):** P4 total ≤ ≈ $15 (≈ 340 Kč), ≤ ≈ $5 per launch, a cap per phase in each
spec; the coordinator stops and asks before the spend would pass 75 % of the P4 total. Expected
≈ 40–60 machine-hours, ≈ 150–250 Kč. Spend is reported from the `run.log`s and checked by the
user against the project-filtered billing report at the P4 review.

## Later (P5)

Moved out of P4 by the user at the joint review (P2 row 63), so P4 closes on the query engine and
the server:

- **Replication:** a follower seeded from an online backup (Phase 26) applies the leader's WAL,
  with bounded lag, crash loops of leader and follower and consistent snapshot reads on the
  follower. The link-or-copy export cut in P2 (row 41; P2 row 60) comes back if the seeding cost
  needs it. Open for P5: the failure model (manual or automatic failover, synchronous or
  asynchronous followers) and the two-node measurement (two processes on one VM, or a gateway
  change for two VMs).
- **Partitions:** the partition id returns to the public API (removed in Phase 22 until
  partitions exist), partitioned tables, partition pruning in the planner, per-partition
  maintenance; single-node first, shard ownership and multi-node placement later (README
  "Distributed / cloud").

## Open questions

For the joint review. Questions 1–3 were decided on 2026-11-26 (P2 rows 63–65); questions 4–10
are taken up in a separate P4 planning session with the user. A proposal for question 4: Q2/Q3
through SQL keep ≤ 3 × DuckDB (one thread, 10 M and 50 M), P2's criteria keep their gates, and
Phase 31 sets the join, fixed-cost and server targets by rules fixed before its runs.

1. **Scope:** decided (P2 row 63): replication and partitions move to P5; P4 closes on the query
   engine and the server.
2. **Delegation:** decided (P2 row 64): P4 is delegated to agent judgment as P2 was, from Phase
   31, with P2's stop rules (a larger machine, spending above the limits, deleting in GCP). In
   addition: Phase 31 sets the targets by rules fixed before its runs and shows them to the user
   for approval before the first measurement; the D3 design choices (questions 6–8) are decided
   at the joint review; a short status for the user after Phase 34, before the join and SQL.
   **P4 does not start until the user says so.**
3. **Budget:** decided (P2 row 65): ≤ ≈ $15 in total, ≤ ≈ $5 per launch; [Budget](#budget).
4. **Targets the user sets:** criterion 3's factor for the joins and whether Q2/Q3 keep ≤ 3 ×;
   criterion 4's fixed-cost factor; criterion 5's network targets; or
   should Phase 31 set them by rules fixed before its runs, as Phase 18 did?
5. **Parallelism:** does P4 add multi-threaded operators? P2 compared against DuckDB on one thread
   because the engine is single-threaded (row 5); a parallel engine changes criterion 3's
   comparison.
6. **SQL parser:** our own (D3's educational goal) or the `sqlparser` crate?
7. **Arrow:** keep our typed vectors internally and offer Arrow only for interchange (results,
   export), or not at all in P4 (README open question 9)?
8. **Protocol:** the PostgreSQL wire protocol, which subset (simple and extended query), and which
   authentication?
9. **Hash join spill:** in P4, or a memory bound that refuses joins above it?
10. **P2 leftovers:** gate P1's time-based write-amplification protocol in P4, or keep it
    reported? (Row 14(c) was closed at the joint review, row 57.)
