# Standing comparison table

- **Status:** Defined (P3 Phase 28, decision-log row 80). **No figures yet:** the drivers are
  built in Phase 30b and the first column is P3's close measurement.
- **Purpose:** NexDB's long-term goal is parity with PostgreSQL on OLTP, SQLite on embedded use
  and DuckDB on analytics. This table says how far it is, on one small workload per
  comparison. It is **reported, never gated** ([process](../development-process.md#measurements)).
- **Rule:** this protocol was fixed before any of its data existed. A change after the first
  column is a stop-and-ask; a changed protocol starts a new table and the old one stays.
- Every later phase that measures on the host adds a dated column. Figures are never edited.

## Host and common rules

- `c3-standard-4-lssd` (4 vCPU, 16 GB, local NVMe), as P2 ([bench host](../bench-gcp.md)). All
  data files on the NVMe disk. One system runs at a time; the page cache is dropped
  (`echo 3 > /proc/sys/vm/drop_caches`) before each system's load.
- **Three runs per cell**, with seeds `1`, `2`, `3` for the key generator. The table shows the
  median run and, in parentheses, the minimum and maximum.
- NexDB is measured **as deployed**: the default configuration with its executor (after
  Phase 30b), WAL preallocation and GC on, `LsmConfig::memory_budget = 4 GiB`, block cache on.
- Versions, package hashes and each system's non-default settings are written to the run's
  `host.txt`.

## 1. OLTP against PostgreSQL

- **Table:** `accounts(id BIGINT PRIMARY KEY, balance BIGINT NOT NULL, filler TEXT NOT NULL)`.
- **Load:** ids `0 … 999 999` in order, `balance = 0`, `filler` = 100 bytes: the id in decimal,
  left-padded with `x` to 100 characters. Loaded in transactions of 1 000 rows; then NexDB
  settles (flush and compaction until idle, a checkpoint), PostgreSQL runs `CHECKPOINT` and
  `VACUUM ANALYZE`.
- **Mix,** drawn per transaction from a ChaCha8 generator seeded with `seed × 1000 + thread`:
  50 % read one row by `id`; 40 % `balance = balance + 1` for one `id`; 10 % insert one row.
  Read and update ids are uniform over the loaded range `0 … 999 999`. Insert ids are
  `1 000 000 + thread + 4 × n` for the thread's `n`-th insert (no conflicts, monotonic per
  thread).
- **Clients:** 4 threads, closed loop, each transaction its own commit, durable before the call
  returns. 30 s warm-up, then a 120 s measured window.
- **Steady-state rule:** if the NexDB engine completed no memtable flush **and** no compaction
  inside the measured window, that run's window is extended in 120 s steps until it has, to at
  most 600 s; the window used is reported. PostgreSQL and SQLite run the same window length as
  the NexDB run with the same seed.
- **NexDB:** row-primary table, in-process, 4 threads, `Durability::Sync`.
- **PostgreSQL:** the Debian 12 `postgresql` package (version recorded), data directory on the
  NVMe disk, `shared_buffers = 4GB`, `fsync = on`, `synchronous_commit = on`,
  `full_page_writes = on`, everything else default. 4 connections over the Unix socket,
  prepared statements, autocommit single-statement transactions, the default isolation level.
- **Reported:** transactions/s; p50, p99 and p99.9 latency over all transactions and per
  operation type; on-disk size of the data directory at the end of the window, before any
  further settling.

## 2. Embedded against SQLite

- The same table, load, mix, seeds, windows and steady-state rule, with **one** thread
  (`thread = 0`).
- **NexDB:** as above with one thread.
- **SQLite:** the library bundled by the driver crate (version recorded), in-process, database
  file on the NVMe disk, `journal_mode = WAL`, `synchronous = FULL`, `cache_size` = 4 GiB,
  default WAL autocheckpoint, prepared statements, one transaction per operation.
- **Reported:** as in 1.

## 3. Analytics against DuckDB

- **Data and queries:** the e-shop analytics data set and its Q1, Q2 and Q3 at 10 M
  `order_lines`, exactly as P2's `analytics` suite generates and runs them
  (`scripts/bench/gce-startup.sh`, `suite_analytics`; the queries are not changed here).
- **NexDB:** column-primary table, loaded, then settled. One thread (scans are
  single-threaded). Warm: each query is run once unmeasured, then 5 times; the median is
  reported.
- **DuckDB,** loaded from the same CSV, the same warm rule, in three configurations:
  the **current stable release** at its **default thread count**; the same release at
  `threads = 1`; and **1.1.3** at `threads = 1`, the bridge to P2's figures. "Current stable"
  is resolved once per dated column from DuckDB's releases and recorded with the archive's
  SHA-256; the download is verified against it.
- **Results must agree:** each query's full result from NexDB is compared with DuckDB's by a
  script that fails on inequality (Phase 30b builds it); a column whose check fails is not
  reported.
- **Reported:** per query, NexDB's time, each DuckDB configuration's time and the three
  ratios; on-disk size of each system's data after its load and settle.

## Asymmetries, stated

- **In-process against a socket.** NexDB and SQLite are called in-process; PostgreSQL pays a
  Unix-socket round trip and a parse-free execute per statement. The OLTP row therefore
  flatters NexDB until P4's server exists; the server's figure then replaces it.
- **Isolation.** NexDB runs snapshot isolation; PostgreSQL its default `READ COMMITTED`;
  SQLite is serializable through a single writer.
- **Group commit.** Each system uses its own: NexDB's flat-combining leader, PostgreSQL's
  `commit_delay = 0` default with WAL flush batching. No system's is tuned.
- **Threads in analytics.** NexDB scans on one thread; DuckDB's default uses all four vCPUs.
  The table shows both DuckDB figures so the gap from parallelism is visible separately.
- **Maturity of the surface.** NexDB has no SQL layer: its side of 1 and 2 is the library API
  and of 3 the query crate's plan API.

## Table

| Comparison | Metric | P3 close |
| --- | --- | --- |
| OLTP, 4 threads | NexDB tx/s; PostgreSQL tx/s; ratio | not yet measured |
| OLTP, 4 threads | p50 / p99 / p99.9 (NexDB; PostgreSQL) | not yet measured |
| Embedded, 1 thread | NexDB tx/s; SQLite tx/s; ratio | not yet measured |
| Embedded, 1 thread | p50 / p99 / p99.9 (NexDB; SQLite) | not yet measured |
| Analytics Q1 | NexDB ms; ÷ DuckDB current default; ÷ current 1 thread; ÷ 1.1.3 1 thread | not yet measured |
| Analytics Q2 | as Q1 | not yet measured |
| Analytics Q3 | as Q1 | not yet measured |
| On-disk size | NexDB; PostgreSQL; SQLite; DuckDB | not yet measured |
