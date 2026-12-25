# Standing comparison table

- **Status:** Active (protocol fixed in P3 Phase 28, decision-log row 80; revised 2026-11-26
  before any data). First recorded measurement column: `2026-12-06` (`1059575`,
  [results](issue-13-results.md)) in [Table](#table) below.
- **Purpose:** RizzDB's long-term goal is parity with PostgreSQL on OLTP, SQLite on embedded use
  and DuckDB on analytics ([P3 plan](../archive/p3-plan.md#phase-28--process-and-tooling)). This table
  says how far it is, on one small workload per comparison. It is **reported, never gated**
  ([process](../development-process.md#measurements)).
- **Rule:** this protocol is fixed before any of its data exists. A change after the first
  column is a stop-and-ask; a changed protocol starts a new table and the old one stays. Every
  later phase that measures on the host adds a dated column. Figures are never edited.

## Host and common rules

- `c3-standard-4-lssd` (4 vCPU, 16 GB, local NVMe), as P2 ([bench host](../bench-gcp.md)). All
  data files are on the NVMe disk. One system runs at a time.
- **Three runs per cell,** seeds `1`, `2`, `3`. **Every run starts from an empty directory and
  its own load.** The page cache is dropped (`echo 3 > /proc/sys/vm/drop_caches`) before a
  run's load and not again. Order per seed: RizzDB first (it fixes the window, below), then the
  competitor.
- **RizzDB as deployed:** the default `EngineConfig` of the measured commit, with Phase 30b's
  default executor unmodified (its worker count is recorded), WAL preallocation and GC on. One
  setting differs from the default: `lsm.memory_budget = 4 GiB` (which gives a 2 GiB block
  cache and a 1 GiB write buffer; the default is 256 MiB). The measurement binary is built
  without the `testing` feature.
- **"Settled"** means the engine's own settle point of Phase 30b (flushes and compactions
  until idle, then a checkpoint), with **no forced full compaction**.
- **Cell value:** each metric's cell is the median of its three run values, with the minimum
  and maximum in parentheses, per metric independently. **Ratio = RizzDB ÷ competitor**
  everywhere (above 1 is better for throughput, worse for time and size).
- Versions, package hashes, every non-default setting and each run's process CPU time
  (user + sys) are written to the run's output.

## 1. OLTP against PostgreSQL

- **Table:** `accounts(id BIGINT PRIMARY KEY, balance BIGINT NOT NULL, filler TEXT NOT NULL)`.
- **Load:** ids `0 … 999 999` in order, `balance = 0`, `filler` = the id in decimal,
  left-padded with `x` to 100 characters; transactions of 1 000 rows. Then RizzDB settles;
  PostgreSQL runs `CHECKPOINT` and `VACUUM ANALYZE`. The ~150 MB table fits every system's
  cache: the comparison is of the commit path and CPU, not of read I/O.
- **One driver binary** runs all three systems. Each thread has a ChaCha8 generator seeded
  with `seed × 1000 + thread`. Per transaction it draws `op = next_u32() % 100` (below 50 read,
  below 90 update, else insert), then, for a read or update, `id = random_range(0..1_000_000)`.
  The thread's `n`-th insert, counted from the start of warm-up, has
  `id = 1 000 000 + thread + 4 × n` and the load's `balance` and `filler` rule (the gaps with
  fewer than four threads are intended). Inserted rows are never read or updated.
- **Statements.** Read: `SELECT balance FROM accounts WHERE id = $1`. Update:
  `UPDATE accounts SET balance = balance + 1 WHERE id = $1`. Insert:
  `INSERT INTO accounts VALUES ($1, 0, $2)`. Because this protocol was fixed in Phase 28 before
  RizzDB had a SQL layer, its driver calls the Rust transaction API directly (a read is a point
  read by primary key returning the whole row; an update reads by key, writes `balance + 1`, and
  commits; an insert writes one row in one transaction). SQL/pgwire benchmarks are reported
  separately (e.g. [Cross-DB E-shop Benchmark](eshop-crossdb-results.md)).
- **Clients:** 4 threads, closed loop; each operation is its own transaction, durable before
  the call returns. 30 s warm-up, then a 120 s measured window.
- **Conflicts.** A RizzDB `WriteConflict` is retried at once with the same id; the
  transaction's latency includes its retries; it counts once; the number of retries is
  reported. Any other error in any system aborts the run.
- **Window rule.** The RizzDB run samples the `accounts` row tree's completed flushes and
  compactions at the window's start and end. If no flush completed inside the window, the same
  run continues in 120 s steps, checked at each step, to at most 600 s, and its figures cover
  the whole extended window. A run that ends without a flush is reported and marked
  `no flush in window`. The numbers of flushes, compactions, checkpoints and GC passes in the
  window are always reported. The competitor's run with the same seed uses the RizzDB run's
  window length.
- **RizzDB:** row-primary table, in-process, `Durability::Sync`.
- **PostgreSQL:** the Debian 12 `postgresql` package (version recorded), data directory on the
  NVMe disk, `shared_buffers = 4GB`, `fsync = on`, `synchronous_commit = on`,
  `full_page_writes = on`, everything else default; 4 connections over the Unix socket through
  the `postgres` crate (synchronous client), prepared statements, autocommit, the default
  isolation level. Its checkpoint count and WAL bytes over the window are reported.
- **Reported:** `tx/s` = transactions completed in the window ÷ window seconds. Latency = the
  client's wall time around the whole transaction call, retries included, all threads pooled;
  p50, p99 and p99.9 are exact nearest-rank percentiles over the window. Per-operation
  percentiles go to the results document, not the table. Size, as defined below.

## 2. Embedded against SQLite

- The same load, generator, statements, window rule and reporting, with **one** thread
  (`thread = 0`).
- **SQLite:** the library bundled by the `rusqlite` crate (`bundled` feature; version
  recorded), in-process, database file on the NVMe disk. DDL:
  `CREATE TABLE accounts(id INTEGER PRIMARY KEY, balance INTEGER NOT NULL, filler TEXT NOT
  NULL)` (the rowid alias, so one B-tree as in the other systems). `PRAGMA journal_mode = WAL`,
  `PRAGMA synchronous = FULL`, `PRAGMA cache_size = -4194304` (4 GiB), default page size and
  WAL autocheckpoint, prepared statements, one transaction per operation. After the load:
  `PRAGMA wal_checkpoint(TRUNCATE)` and `ANALYZE`.

## 3. Analytics against DuckDB

- **Data:** the e-shop analytics data set at 10 M `order_lines`, generated as P2's `analytics`
  suite generates it, with P2's data seed in all three runs. A run is a fresh load of both
  systems from the same CSV.
- **Queries:** Q1, Q2 and Q3 of that suite; the timed statements are P2's, unchanged.
- **RizzDB:** the common rules above (as deployed, 4 GiB budget), column-primary table, loaded,
  then settled. Scans run on one thread.
- **DuckDB:** database file on the NVMe disk, default `memory_limit`, in three configurations:
  the **current stable release** at its **default thread count**; the same release at
  `threads = 1`; and **1.1.3** at `threads = 1`. "Current stable" is resolved once per dated
  column from DuckDB's releases and recorded with the archive's SHA-256, against which the
  download is verified.
- **Timing, both systems:** one process per configuration; the sequence Q1, Q2, Q3 is run six
  times; the first round is discarded; a query's time is the median of its other five. DuckDB
  is timed by its CLI's `.timer on` real time (millisecond resolution), RizzDB by its harness's
  wall clock.
- **This is not P2's protocol.** P2's criterion 4 ran RizzDB with the default configuration and
  no executor after a forced full compaction, and took DuckDB's median of three rounds. P3's
  close measurement re-measures criterion 4 by P2's protocol separately; the two figures are
  reported side by side and not mixed.
- **Results must agree.** A separate, untimed pass emits each query's full result rows from
  both systems, and a script that fails on inequality compares them (Phase 30b). A column
  whose check fails is not reported.
- **Reported:** per query, RizzDB's time, each DuckDB configuration's time and the three
  ratios; size, as defined below.

## On-disk size

`du -sb` (apparent bytes) of the system's data directory at the end of the run, before any
further settling, as two numbers: the total, and the total without the write-ahead log (RizzDB's
WAL segments, PostgreSQL's `pg_wal`, SQLite's `-wal` and `-shm` files).

## Asymmetries, stated

- **In-process against a socket.** RizzDB and SQLite are called in-process; PostgreSQL pays a
  Unix-socket round trip per statement. The OLTP row flatters RizzDB until P4's server exists.
  A row "OLTP over the server" is declared here for that time; the in-process row stays.
- **Isolation and conflicts.** RizzDB runs snapshot isolation and aborts and retries a
  write/write conflict; PostgreSQL at its default `READ COMMITTED` waits on the row lock;
  SQLite has a single writer.
- **Group commit.** Each system uses its own; none is tuned.
- **Deferred work.** RizzDB flushes and may compact inside the window. PostgreSQL at its
  defaults normally completes no checkpoint in a window this short after the explicit
  `CHECKPOINT`, and pays full-page images after it, mostly in warm-up. SQLite checkpoints
  inline. The reported flush, compaction and checkpoint counts show what each run paid.
- **Background threads.** RizzDB's worker pool and PostgreSQL's auxiliary processes use the
  other vCPUs; SQLite does everything on the caller's thread. Process CPU time is reported.
- **Threads in analytics.** RizzDB scans on one thread; DuckDB's default uses all four vCPUs.
  Both DuckDB figures are shown so the gap from parallelism is visible separately.
- **Analytics schema.** RizzDB's `order_lines` has the primary key `(order_id, line)` with its
  key tree, drops the CSV's `id` column and stores money as `Decimal` and the day as `Date`;
  DuckDB loads eight `BIGINT` columns, `id` included, with no key or index. This affects size
  and may affect scan cost.
- **Point reads.** RizzDB's read returns the whole row; the SQL systems return `balance`.
- **Versions.** DuckDB is its current stable release, re-resolved per column; PostgreSQL is
  what Debian 12 ships; SQLite is what the driver bundles. All are recorded.
- **Surface.** This Phase 28 protocol drives RizzDB through its Rust library API (parts 1–2) and
  query-crate plan API (part 3), rather than SQL/pgwire (added in later milestones and benchmarked
  separately).

## Table (Protocol v2 — PostgreSQL 19 via PGDG, SQLite `3.55.0` via `rusqlite 0.44`, DuckDB `v2.0.1`)

Started 2026-12-25 with explicit user sign-off (`IS-nw6x`) to compare against current upstream
PostgreSQL 19 instead of Debian 12's stock PostgreSQL 15; all other rules (host, seeds, load,
statements, 120 s window + flush rule, 10M `order_lines` analytics) are unchanged. The Protocol v1
table stays preserved below.

| Comparison | Metric | 2026-12-25 (`7b367b0`, [results](is-nw6x-standing-results.md)) |
| --- | --- | --- |
| OLTP, 4 threads | tx/s: RizzDB; PostgreSQL 19.0; ratio | 34,299.4 (33,520.2–36,342.3); 27,067.0 (26,764.3–27,152.1); **1.27x** |
| OLTP, 4 threads | p50 / p99 / p99.9: RizzDB; PostgreSQL 19.0 | 110.6 (108.9–125.5) / 273.0 (257.6–276.1) / 1,933.4 (1,919.9–1,937.5) µs; 142.6 (136.6–147.0) / 334.4 (332.1–337.3) / 1,956.3 (1,943.3–1,970.4) µs |
| OLTP, 4 threads | size, total and without WAL: RizzDB; PostgreSQL 19.0 | 172.0 (170.7–201.1) / 108.0 MiB (64.0 MiB WAL retained); 1,046.7 (1,029.5–1,046.9) / 278.7 (277.5–278.9) MiB |
| Embedded, 1 thread | tx/s: RizzDB; SQLite 3.55.0; ratio | 16,502.5 (16,493.2–17,304.6); 10,871.6 (10,842.3–11,017.4); **1.52x** |
| Embedded, 1 thread | p50 / p99 / p99.9: RizzDB; SQLite 3.55.0 | 82.9 (81.0–83.0) / 147.9 (141.3–165.6) / 394.6 (326.2–398.2) µs; 76.4 (17.8–78.8) / 1,785.6 (1,783.4–1,787.2) / 1,985.1 (1,981.7–1,988.3) µs |
| Embedded, 1 thread | size, total and without WAL: RizzDB; SQLite 3.55.0 | 248.4 (248.4–249.6) / 120.4 MiB (128.0 MiB WAL retained); 126.6 (126.4–126.6) / 126.6 (126.4–126.6) MiB |
| Analytics Q1 | RizzDB ms; ratio to DuckDB `v2.0.1` def (4t); 1t; to `v1.1.3` 1t | 31.98 (31.47–32.12) ms; **7.99x** (4.00 ms); **3.55x** (9.00 ms); **3.20x** (10.00 ms) |
| Analytics Q2 | as Q1 | 54.50 (54.44–55.05) ms; **2.37x** (23.00 ms); **1.05x** (52.00 ms); **1.51x** (36.00 ms) |
| Analytics Q3 | as Q1 | 42.86 (42.26–43.27) ms; **3.06x** (14.00 ms); **1.34x** (32.00 ms); **1.34x** (32.00 ms) |
| Analytics | size: RizzDB; DuckDB `v2.0.1` | 280.1 (280.1–280.1) MiB; 185.3 (185.3–185.3) MiB |

## Table (Protocol v1 — historical, Debian 12 PostgreSQL 15.20, SQLite 3.46.0, DuckDB v1.5.6)

| Comparison | Metric | P3 close | 2026-12-06 (`1059575`, [results](issue-13-results.md)) |
| --- | --- | --- | --- |
| OLTP, 4 threads | tx/s: RizzDB; PostgreSQL; ratio | not yet measured | 32,070.1 (30,627.7–32,554.6); 25,589.4 (25,259.6–25,683.0); **1.25x** |
| OLTP, 4 threads | p50 / p99 / p99.9: RizzDB; PostgreSQL | not yet measured | 114.3 (110.3–118.0) / 314.6 (288.3–513.7) / 2,340.9 (2,325.2–2,494.6) µs; 148.3 (141.6–148.4) / 474.8 (474.1–550.8) / 2,380.3 (2,377.4–2,384.3) µs |
| OLTP, 4 threads | size, total and without WAL: RizzDB; PostgreSQL | not yet measured | 706.7 (662.8–716.7) / 578.7 MiB (128.0 MiB WAL retained); 960.4 (814.6–994.1) / 272.4 (270.6–274.1) MiB |
| Embedded, 1 thread | tx/s: RizzDB; SQLite; ratio | not yet measured | 17,067.3 (16,983.1–18,089.0); 9,830.1 (9,577.7–10,120.5); **1.74x** |
| Embedded, 1 thread | p50 / p99 / p99.9: RizzDB; SQLite | not yet measured | 78.5 (77.4–79.4) / 142.7 (142.6–159.2) / 493.8 (441.9–494.0) µs; 77.4 (25.8–77.6) / 2,121.0 (2,111.6–2,121.8) / 2,862.5 (2,395.6–3,225.6) µs |
| Embedded, 1 thread | size, total and without WAL: RizzDB; SQLite | not yet measured | 639.3 (639.0–641.7) / 511.3 MiB (128.0 MiB WAL retained); 125.0 (124.3–125.2) / 125.0 (124.3–125.2) MiB |
| Analytics Q1 | RizzDB ms; ratio to DuckDB current at default threads; at 1 thread; to 1.1.3 at 1 thread | not yet measured | 23.13 (22.88–23.15) ms; **3.86x** (6.00 ms); **1.93x** (12.00 ms); **2.31x** (10.00 ms) |
| Analytics Q2 | as Q1 | not yet measured | 44.94 (44.77–44.99) ms; **2.37x** (19.00 ms); **1.12x** (40.00 ms); **1.25x** (36.00 ms) |
| Analytics Q3 | as Q1 | not yet measured | 40.48 (40.41–40.58) ms; **2.53x** (16.00 ms); **1.19x** (34.00 ms); **1.27x** (32.00 ms) |
| Analytics | size: RizzDB; DuckDB | not yet measured | 666.3 (666.3–666.3) MiB; 185.0 (185.0–185.3) MiB |
