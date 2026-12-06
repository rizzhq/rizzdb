# RizzDB against DuckDB, SQLite and ClickHouse: reads on one vCPU

- **Status:** first results, 2026-12-04 (ISS-0085). Reads only; writes and a mixed load are
  ISS-0095.
- **Purpose:** where RizzDB stands against the engines its workloads are compared with, on
  the same data and queries, and what each gap would take to close. Reported, never gated
  ([process, "Measurements"](../development-process.md#measurements)). The figures are a
  benchmark's: they show where a cost is; each issue below names the class of workloads that
  has the cost.
- **How to repeat:** [bench-gcp.md, "The engine comparison"](../bench-gcp.md);
  the script is `scripts/bench/compare/compare.py`.

## Protocol

- **Data** (generated from a seed): `facts`, 1M rows of 16 columns (integer keys of 10, 1000
  and 100k values, a timestamp, amounts, a boolean, text columns of 5, 1000 and near-unique
  values, four padding columns), `dims` (1000 rows), `big_dims` (100k rows). Every engine
  loads the same files and has the primary keys and three secondary indexes on `facts`
  (`(dim_id, id)`, `(grp, amount, id)`, `(ts, id)`); DuckDB keeps them as ART indexes,
  ClickHouse has none beyond its ordering by `id`.
- **Engines:** RizzDB at the measured commit with row-primary tables (its default) and with
  column-primary tables, DuckDB 2.0.1, SQLite (Python 3.12's), ClickHouse through chDB 4.5.1
  (MergeTree). All embedded in the measuring process, one thread per query, a 300 MiB memory
  limit where the engine has one.
- **A time** covers a statement from its text to all its rows in the caller's memory. Warm:
  the median of the repeats (7 for a scan, 21 for a serving query, each with another key)
  after two unmeasured runs; a query stops repeating after 4 s. Cold: the first query of a
  fresh process.
- **Rows are compared** across engines (sorted, numbers to nine significant digits); a query
  whose rows differ has no ratio.
- **Where:** a Cloud Run job, 1 vCPU and 512 MiB (the demo's instance), each engine and class
  a task of its own on a fresh instance; the databases are built into the image. The same
  script in the development session gave the same picture (noted where it differs).

## Results

Times are in ms; in parentheses the ratio to the fastest engine of the row, which is in bold.

### Cloud Run job, 1 vCPU / 512 MiB

Run `cmp-1372c4f-1` (commit `1372c4f`, 2026-12-04): 45 tasks, each a fresh instance, three
tasks per engine and class; a cell is the median of the three tasks' medians (cold: of their one reading each). All
45 tasks succeeded.

#### Scans (warm)

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| sum of one column | 2503 (1310.2x) | 9.24 (4.8x) | **1.91** | 78.44 (41.1x) | 18.11 (9.5x) | yes |
| sum of three columns | 2926 (501.1x) | 36.61 (6.3x) | **5.84** | 217 (37.1x) | 42.86 (7.3x) | yes |
| filter 0.01 % | 2899 (38651.7x) | 2.99 (39.9x) | 3.79 (50.5x) | **0.075** | 24.43 (325.7x) | yes |
| filter 1 % | 2846 (665.3x) | 8.63 (2.0x) | **4.28** | 27.43 (6.4x) | 27.82 (6.5x) | yes |
| filter 10 % | 2848 (626.3x) | 11.45 (2.5x) | **4.55** | 281 (61.9x) | 28.04 (6.2x) | yes |
| filter 50 % | 2913 (623.4x) | 26.21 (5.6x) | **4.67** | 1532 (327.8x) | 32.11 (6.9x) | yes |
| two predicates | 2860 (583.5x) | 49.77 (10.2x) | **4.90** | 147 (29.9x) | 19.34 (3.9x) | yes |
| text equality | 3076 (349.5x) | 181 (20.6x) | **8.80** | 159 (18.1x) | 44.81 (5.1x) | yes |
| LIKE on a long text | 3619 (1534.0x) | 377 (159.9x) | 62.56 (26.5x) | 193 (81.9x) | **2.36** | yes |
| group by 10 integers | 3139 (338.8x) | 18.89 (2.0x) | **9.26** | 123 (13.3x) | 40.04 (4.3x) | yes |
| group by 5 texts | 3260 (291.7x) | 179 (16.1x) | **11.18** | 671 (60.1x) | 63.44 (5.7x) | yes |
| group by 1000 texts | 3424 (295.9x) | 364 (31.5x) | **11.57** | 791 (68.4x) | 51.19 (4.4x) | yes |
| group by 100k integers, top 10 | 3157 (89.8x) | 115 (3.3x) | **35.16** | 784 (22.3x) | 61.40 (1.7x) | yes |
| group by two keys | 3474 (125.4x) | 257 (9.3x) | **27.70** | 4066 (146.8x) | 126 (4.5x) | yes |
| top 10 by a column | 3040 (618.9x) | 21.93 (4.5x) | **4.91** | 170 (34.6x) | 19.32 (3.9x) | yes |
| count distinct | error | error | 8.10 (3.6x) | **2.25** | 16.59 (7.4x) | yes |
| join to 1000 rows, group | 3232 (206.4x) | 46.53 (3.0x) | **15.66** | 3148 (201.0x) | 85.85 (5.5x) | yes |
| join to 100k rows, group | 3600 (81.8x) | 113 (2.6x) | **44.03** | 1988 (45.1x) | 128 (2.9x) | yes |
| filtered join | 3028 (436.3x) | 9.18 (1.3x) | **6.94** | 289 (41.6x) | 34.83 (5.0x) | yes |

#### Serving (each repeat another key)

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key | 13.71 (4.8x) | 3.13 (1.1x) | **2.85** | 25.86 (9.1x) | 12.82 (4.5x) | yes |
| three columns by primary key | 0.019 (1.6x) | **0.012** | 0.577 (48.1x) | 0.031 (2.6x) | 4.07 (339.5x) | yes |
| indexed equality, limit 20 | 12.78 (13.8x) | 10.08 (10.9x) | 2.51 (2.7x) | **0.927** | 10.39 (11.2x) | yes |
| indexed range, limit 50 | 25.99 (9.0x) | 11.51 (4.0x) | **2.90** | 13.58 (4.7x) | 24.09 (8.3x) | yes |
| filter, top 24 by amount | 0.286 (2.3x) | **0.131** | 10.80 (86.4x) | **0.125** | 48.50 (388.0x) | yes |
| ten rows by key list | 2697 (5459.5x) | 27.62 (55.9x) | 0.995 (2.0x) | **0.494** | 7.28 (14.7x) | yes |
| row joined to its dimension | 0.089 (2.2x) | **0.040** | 1.11 (27.7x) | 0.049 (1.2x) | 5.50 (137.5x) | yes |
| indexed equality, aggregate | 20.55 (31.2x) | **0.658** | 4.18 (6.4x) | 23.18 (35.2x) | 30.12 (45.8x) | yes |

#### The first query of a fresh instance

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| first query: aggregate | 2405 (20.7x) | **116** | 160 (1.4x) | 172 (1.5x) | 146 (1.3x) | yes |
| first query: row by key | **1.48** | 18.71 (12.6x) | 112 (75.3x) | 31.94 (21.6x) | 242 (163.3x) | yes |
| first query: indexed range | 15.55 (36.5x) | 12.26 (28.8x) | 22.22 (52.2x) | **0.426** | 89.69 (210.6x) | yes |

#### Operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 1184 | 225 | 396 |
| rizzdb-column | 1090 | 42 | 255 |
| duckdb | 508 | 113 | 196 |
| sqlite | 18.68 | 26 | 153 |
| clickhouse | 164 | 287 | 124 |

#### Errors

- rizzdb-column, scan, count distinct: invalid query: expected RParen, found Some(Ident("dim_id"))
- rizzdb-row, scan, count distinct: invalid query: expected RParen, found Some(Ident("dim_id"))

Reading the serving and first-query tables: on a fresh Cloud Run instance the database files
are not in memory, and one read of a block that is not costs 10–15 ms there (RizzDB's
row by key: 0.3 ms when its block is cached, 11–15 ms when not; SQLite's: 0.25 ms and
10–35 ms). Each repeat reads another key, so most medians are the price of one or two such
reads, not the engine's CPU time. DuckDB reads large segments on its first queries (20–135 ms
each) and answers from memory afterwards; "three columns by primary key" and the last two
serving queries reuse blocks the queries before them read. The open times likewise include
reading the files' metadata from the image for the first time.

### Cloud Run job again, after the changes (2026-12-06)

Run `cmp-1206-1` (commit `6d61f1c`, the changes of "Changes since the first results" up to
ISS-0122): the same job and protocol, 45 of 45 tasks succeeded. The tables above stay as the
first results; the gaps below quote them.

#### scan

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| sum of one column | 288 (182.9x) | 2.40 (1.5x) | **1.58** | 72.77 (46.2x) | 24.15 (15.3x) | yes |
| sum of three columns | 338 (73.3x) | 6.67 (1.4x) | **4.61** | 201 (43.5x) | 68.34 (14.8x) | yes |
| filter 0.01 % | 328 (5566.1x) | 3.32 (56.3x) | 2.92 (49.4x) | **0.059** | 39.79 (674.3x) | yes |
| filter 1 % | 332 (83.8x) | 4.52 (1.1x) | **3.96** | 19.65 (5.0x) | 42.29 (10.7x) | yes |
| filter 10 % | 338 (83.4x) | 5.24 (1.3x) | **4.05** | 238 (58.8x) | 42.87 (10.6x) | yes |
| filter 50 % | 369 (84.6x) | 8.58 (2.0x) | **4.35** | 1177 (270.3x) | 48.39 (11.1x) | yes |
| two predicates | 367 (93.2x) | 10.35 (2.6x) | **3.94** | 118 (29.9x) | 29.64 (7.5x) | yes |
| text equality | 474 (66.9x) | 9.60 (1.4x) | **7.08** | 140 (19.8x) | 74.20 (10.5x) | yes |
| LIKE on a long text | 544 (155.4x) | 186 (53.2x) | 63.93 (18.2x) | 179 (51.2x) | **3.50** | yes |
| group by 10 integers | 299 (47.3x) | **6.33** | 8.73 (1.4x) | 114 (18.0x) | 56.94 (9.0x) | yes |
| group by 5 texts | 560 (53.8x) | 11.70 (1.1x) | **10.40** | 621 (59.7x) | 85.50 (8.2x) | yes |
| group by 1000 texts | 616 (46.9x) | 15.77 (1.2x) | **13.12** | 732 (55.8x) | 79.43 (6.1x) | yes |
| group by 100k integers, top 10 | 517 (15.5x) | 83.47 (2.5x) | **33.44** | 721 (21.6x) | 98.86 (3.0x) | yes |
| group by two keys | 595 (21.1x) | **28.13** | **29.19** | 3312 (117.7x) | 174 (6.2x) | yes |
| top 10 by a column | 315 (71.1x) | 9.32 (2.1x) | **4.43** | 149 (33.7x) | 27.37 (6.2x) | yes |
| count distinct | 284 (178.4x) | 11.21 (7.0x) | 6.20 (3.9x) | **1.59** | 23.31 (14.6x) | yes |
| join to 1000 rows, group | 340 (20.9x) | 18.01 (1.1x) | **16.23** | 2631 (162.1x) | 111 (6.8x) | yes |
| join to 100k rows, group | 429 (10.2x) | 71.80 (1.7x) | **42.11** | 1742 (41.4x) | 184 (4.4x) | yes |
| filtered join | 324 (50.9x) | **6.36** | **6.56** | 223 (35.0x) | 53.99 (8.5x) | yes |

#### serving

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key | 4.70 (1.9x) | 11.27 (4.6x) | **2.45** | 17.97 (7.3x) | 18.58 (7.6x) | yes |
| three columns by primary key | 0.021 (1.2x) | **0.017** | 0.585 (34.4x) | 0.031 (1.8x) | 5.21 (306.2x) | yes |
| indexed equality, limit 20 | 13.23 (15.2x) | 10.42 (12.0x) | 2.41 (2.8x) | **0.868** | 12.51 (14.4x) | yes |
| indexed range, limit 50 | 18.94 (6.7x) | 11.98 (4.2x) | **2.84** | 13.39 (4.7x) | 28.35 (10.0x) | yes |
| filter, top 24 by amount | 0.292 (2.5x) | 0.189 (1.6x) | 10.52 (89.2x) | **0.118** | 71.98 (610.0x) | yes |
| ten rows by key list | 12.11 (27.3x) | 0.699 (1.6x) | 1.01 (2.3x) | **0.443** | 9.46 (21.4x) | yes |
| row joined to its dimension | 0.080 (1.8x) | 0.066 (1.5x) | 1.11 (24.6x) | **0.045** | 7.68 (170.6x) | yes |
| indexed equality, aggregate | 50.77 (62.1x) | **0.818** | 4.14 (5.1x) | 26.32 (32.2x) | 38.27 (46.8x) | yes |

#### cold

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| first query: aggregate | 1634 (19.5x) | **83.64** | 134 (1.6x) | 172 (2.1x) | 131 (1.6x) | yes |
| first query: row by key | **1.27** | 26.54 (20.9x) | 98.70 (77.6x) | 30.95 (24.3x) | 268 (211.0x) | yes |
| first query: indexed range | 14.80 (24.1x) | 15.68 (25.5x) | 10.14 (16.5x) | **0.614** | 89.75 (146.2x) | yes |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 1347 | 127 | 396 |
| rizzdb-column | 913 | 67 | 252 |
| duckdb | 343 | 114 | 196 |
| sqlite | 15.28 | 27 | 153 |
| clickhouse | 163 | 288 | 124 |

Against the first run, on the same kind of instance: a scan of a row-primary table 2.5–3.6 s
→ 0.28–0.6 s; of a column-primary table, text equality 162 → 9.6 ms, a grouping by a text
137–250 → 12–16 ms, two predicates 30 → 10 ms, `COUNT(DISTINCT)` an error → 11 ms; ten rows
by a key list 28 → 0.7 ms (column-primary; row-primary 2.7 s → 12 ms, which is block reads).
Column-primary scans are now level with DuckDB to 2.6 times behind on every statement but
`LIKE` and `COUNT(DISTINCT)`. The serving rows with 5–19 ms are reads of blocks not in
memory, as said above; the open (0.9–1.3 s against 0.34 s for DuckDB) is the largest
remaining difference of a fresh instance.

### Development session (files in memory)

The same script and data on the session's container, one run. The scan class agrees with the
job's within a factor of two; the serving class shows the engines' own cost without the
file system's.

#### Serving (warm, files in memory)

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key | **0.042** | 1.64 (39.1x) | 1.39 (33.2x) | 0.058 (1.4x) | 6.40 (152.5x) |
| three columns by primary key | 0.011 (1.1x) | **0.010** | 0.548 (54.8x) | **0.010** | 4.20 (419.8x) |
| indexed equality, limit 20 | 0.203 (5.2x) | **0.039** | 1.97 (50.4x) | 0.096 (2.5x) | 6.58 (168.6x) |
| indexed range, limit 50 | 0.135 (2.0x) | 0.123 (1.8x) | 2.24 (32.5x) | **0.069** | 12.43 (180.2x) |
| filter, top 24 by amount | 0.105 (1.5x) | 0.169 (2.4x) | 7.03 (101.8x) | **0.069** | 24.52 (355.4x) |
| ten rows by key list | 2254 (38858.6x) | 20.82 (359.0x) | 0.978 (16.9x) | **0.058** | 5.02 (86.6x) |
| row joined to its dimension | 0.090 (4.1x) | 0.034 (1.5x) | 1.01 (46.1x) | **0.022** | 5.34 (242.6x) |
| indexed equality, aggregate | 17.74 (38.2x) | **0.465** | 3.15 (6.8x) | 2.07 (4.4x) | 14.69 (31.6x) |

#### The first query of a fresh process (files in memory)

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| first query: aggregate | 1766 (168.5x) | **10.48** | 11.87 (1.1x) | 60.02 (5.7x) | 25.50 (2.4x) |
| first query: row by key | 0.244 (6.4x) | 2.16 (56.9x) | 6.61 (174.0x) | **0.038** | 33.22 (874.2x) |
| first query: indexed range | 0.394 (3.1x) | 0.342 (2.7x) | 7.58 (59.7x) | **0.127** | 14.91 (117.4x) |

Open: 27 ms (row-primary), 23 ms (column-primary), 25 ms (DuckDB), 0.5 ms (SQLite), 51 ms
(ClickHouse).

### Writes and a mixed load (development session, 2026-12-05)

- ISS-0095. The same data (1M rows) and engines; each engine and class on a copy of its
  built database on this session's disk, one run. A time is the median of a statement's
  repeats (200 single-row statements, 3 to 5 of the others, each with other rows); the mixed
  class repeats a read while a second connection writes a statement every 5 ms (a row
  inserted or updated by key), and reports the reads' median, their 99th percentile and
  the writes done a second.
- Durability as each engine would be deployed for data that must survive a crash: RizzDB
  and DuckDB as they are (a commit is synced to the log), SQLite in WAL mode with
  `synchronous=FULL`, ClickHouse as it is (an insert is not synced; an UPDATE or DELETE is
  a mutation of the parts, waited for).
- **The single-row commits are not comparable here:** this machine's disk answers a sync
  in 0.01 ms or in 2 to 4 ms depending on the file's state, not on the engine (RizzDB's
  commit calls `fdatasync` once, measured with `strace`; the same statement took 0.13 ms
  in one run and 4.0 ms in another). ISS-0124 measures them on a disk with a real sync.
- The bulk load is each engine's own way to load the three tables' files: RizzDB through
  SQL inserts in transactions of 5000 rows (it has no other), the references from the
  files in bulk; the secondary indexes are built by all.

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.129** | 0.135 (1.1x) | 1.81 (14.1x) | 0.329 (2.6x) | 2.20 (17.1x) | yes |
| insert 1000 rows in one statement | 7.16 (1.5x) | 7.39 (1.6x) | 132 (27.6x) | 66.45 (13.9x) | **4.76** | yes |
| insert 5000 rows in one statement | 39.24 (2.4x) | 54.97 (3.3x) | 747 (45.2x) | 134 (8.1x) | **16.51** | yes |
| update a row by key, a commit each | **0.134** | 2.23 (16.7x) | 2.29 (17.2x) | 0.161 (1.2x) | 672 (5034.1x) | yes |
| update 1 % of the rows by a predicate | 2105 (152.7x) | 2723 (197.5x) | **13.78** | 197 (14.3x) | 796 (57.7x) | yes |
| delete a row by key, a commit each | 0.159 (1.1x) | 0.185 (1.3x) | 1.32 (8.9x) | **0.148** | 579 (3913.0x) | yes |
| delete 1 % of the rows by a predicate | 2291 (29.0x) | 2949 (37.3x) | **78.98** | 399 (5.0x) | 460 (5.8x) | yes |
| bulk load of the three tables | 15981 (12.3x) | 24610 (18.9x) | 3357 (2.6x) | 6154 (4.7x) | **1301** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.019 (2.7x) | 0.018 (2.6x) | 0.823 (117.6x) | **0.007** | 9.90 (1414.1x) |  |
| indexed range, limit 50, inserts beside | 0.154 (3.0x) | 0.110 (2.2x) | 2.42 (47.5x) | **0.051** | 16.73 (328.1x) |  |
| row by primary key, updates beside | 0.018 (3.0x) | 0.018 (3.0x) | 0.908 (151.3x) | **0.006** | 60.82 (10135.9x) |  |
| group by 10 integers, inserts beside | 224 (47.3x) | **4.74** | 8.62 (1.8x) | 63.73 (13.4x) | 20.88 (4.4x) |  |
| sum of one column, updates beside | 204 (70.0x) | **2.91** | **2.99** | 34.55 (11.9x) | 945 (324.9x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.053; 195/s | 0.053; 193/s | 1.87; 195/s | 0.037; 192/s | 16.27; 107/s |
| indexed range, limit 50, inserts beside | 0.328; 194/s | 0.236; 182/s | 4.22; 195/s | 0.138; 190/s | 32.39; 62/s |
| row by primary key, updates beside | 0.055; 195/s | 0.043; 195/s | 2.07; 194/s | 0.030; 175/s | 87.02; 16/s |
| group by 10 integers, inserts beside | 240; 194/s | 10.55; 195/s | 13.10; 195/s | 110; 193/s | 58.75; 46/s |
| sum of one column, updates beside | 255; 194/s | 4.99; 195/s | 5.31; 195/s | 55.12; 192/s | 1063; 1/s |

- Peak memory of the write class: RizzDB 703 (row) and 752 MiB (column), DuckDB 455,
  SQLite 48, ClickHouse 687. RizzDB's peak is its UPDATE and DELETE by a predicate, which
  read the whole table into memory (ISS-0122): an update of 121 rows alone takes 1.9 s and
  685 MiB.

### Bench VM: every class on a local NVMe SSD, the writes on a persistent disk too (2026-12-06)

- ISS-0124. Run `cmpw-1206-1`, suite `compare-write` (`docs/bench-gcp.md`), commit `4519b9d`:
  a `c3-standard-4-lssd` VM (4 vCPU, 16 GiB), 1M rows, the protocol of the two sections above,
  one run. The page cache holds every file, so the read classes are warm; the write classes'
  commits go to the disk named.
- The disks' own sync, `fio` (4 KiB written, then `fdatasync`), ms: local NVMe SSD median
  0.08, mean 0.15, 99th percentile 0.33; `pd-balanced` median 0.80, mean 0.89, 99th
  percentile 5.8. The engines' single-row commits on the persistent disk are below `fio`'s
  median there (0.3 to 0.6 ms): an append to a log already allocated syncs faster than
  `fio`'s growing file. Read the commit rows against each other, not against `fio`.
- Group commit (several writers at once) is not in the script: ISS-0126.

**Local NVMe SSD**

#### scan

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| sum of one column | 170 (139.2x) | 1.79 (1.5x) | **1.22** | 43.88 (35.9x) | 6.26 (5.1x) | yes |
| sum of three columns | 207 (62.8x) | 5.05 (1.5x) | **3.30** | 130 (39.5x) | 15.50 (4.7x) | yes |
| filter 0.01 % | 206 (5146.8x) | 2.11 (52.7x) | 2.05 (51.1x) | **0.040** | 6.78 (169.5x) | yes |
| filter 1 % | 207 (77.2x) | **2.68** | **2.68** | 12.57 (4.7x) | 9.85 (3.7x) | yes |
| filter 10 % | 209 (76.6x) | 3.60 (1.3x) | **2.73** | 139 (51.0x) | 10.19 (3.7x) | yes |
| filter 50 % | 221 (77.2x) | 5.46 (1.9x) | **2.87** | 698 (243.4x) | 10.92 (3.8x) | yes |
| two predicates | 230 (85.7x) | 5.67 (2.1x) | **2.68** | 76.72 (28.6x) | 7.60 (2.8x) | yes |
| text equality | 295 (47.5x) | **6.20** | 6.67 (1.1x) | 91.63 (14.8x) | 19.32 (3.1x) | yes |
| LIKE on a long text | 316 (186.6x) | 131 (77.2x) | 35.24 (20.8x) | 120 (70.8x) | **1.70** | yes |
| group by 10 integers | 188 (55.3x) | **3.40** | 5.17 (1.5x) | 78.36 (23.1x) | 13.88 (4.1x) | yes |
| group by 5 texts | 343 (52.4x) | 7.62 (1.2x) | **6.54** | 372 (56.8x) | 26.63 (4.1x) | yes |
| group by 1000 texts | 331 (49.8x) | 8.42 (1.3x) | **6.64** | 468 (70.5x) | 17.50 (2.6x) | yes |
| group by 100k integers, top 10 | 236 (10.8x) | 37.76 (1.7x) | **21.86** | 497 (22.8x) | **21.76** | yes |
| group by two keys | 366 (27.4x) | 20.37 (1.5x) | **13.35** | 2079 (155.7x) | 47.65 (3.6x) | yes |
| top 10 by a column | 189 (58.3x) | 4.30 (1.3x) | **3.25** | 96.02 (29.6x) | 7.29 (2.2x) | yes |
| count distinct | 167 (172.4x) | 8.26 (8.5x) | 5.23 (5.4x) | **0.971** | 6.98 (7.2x) | yes |
| join to 1000 rows, group | 197 (25.1x) | 9.96 (1.3x) | **7.83** | 1549 (197.9x) | 27.20 (3.5x) | yes |
| join to 100k rows, group | 245 (10.7x) | 32.12 (1.4x) | **22.80** | 1028 (45.1x) | 54.43 (2.4x) | yes |
| filtered join | 201 (65.2x) | **3.08** | 4.02 (1.3x) | 140 (45.3x) | 14.45 (4.7x) | yes |

#### serving

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key | 0.037 (1.2x) | 5.10 (164.5x) | 0.989 (31.9x) | **0.031** | 4.34 (140.0x) | yes |
| three columns by primary key | 0.012 (1.1x) | **0.011** | 0.374 (34.0x) | 0.012 (1.1x) | 2.21 (201.4x) | yes |
| indexed equality, limit 20 | 0.147 (4.1x) | **0.036** | 1.58 (44.0x) | 0.081 (2.3x) | 4.03 (111.8x) | yes |
| indexed range, limit 50 | 0.107 (1.7x) | 0.162 (2.6x) | 1.88 (30.4x) | **0.062** | 8.90 (143.6x) | yes |
| filter, top 24 by amount | 0.082 (2.7x) | 0.076 (2.5x) | 6.17 (205.8x) | **0.030** | 16.17 (539.1x) | yes |
| ten rows by key list | 0.182 (4.9x) | 0.094 (2.5x) | 0.750 (20.3x) | **0.037** | 3.47 (93.7x) | yes |
| row joined to its dimension | 0.042 (1.9x) | 0.034 (1.5x) | 0.844 (38.4x) | **0.022** | 3.61 (164.1x) | yes |
| indexed equality, aggregate | 5.34 (15.0x) | **0.357** | 2.67 (7.5x) | 1.33 (3.7x) | 11.43 (32.0x) | yes |

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.119** | 0.130 (1.1x) | 1.41 (11.8x) | 0.267 (2.2x) | 1.65 (13.9x) | yes |
| insert 1000 rows in one statement | 6.10 (1.5x) | 6.23 (1.5x) | 113 (27.2x) | 64.59 (15.5x) | **4.18** | yes |
| insert 5000 rows in one statement | 33.07 (2.3x) | 35.25 (2.5x) | 613 (42.7x) | 163 (11.4x) | **14.33** | yes |
| update a row by key, a commit each | **0.151** | 0.188 (1.2x) | 1.76 (11.7x) | 0.174 (1.2x) | 599 (3966.2x) | yes |
| update 1 % of the rows by a predicate | 314 (27.6x) | 109 (9.6x) | **11.35** | 240 (21.1x) | 590 (52.0x) | yes |
| delete a row by key, a commit each | **0.152** | 0.181 (1.2x) | 1.09 (7.3x) | **0.149** | 568 (3813.6x) | yes |
| delete 1 % of the rows by a predicate | 418 (6.2x) | 221 (3.3x) | **67.60** | 519 (7.7x) | 374 (5.5x) | yes |
| bulk load of the three tables | 14591 (11.5x) | 20286 (16.0x) | 3389 (2.7x) | 6983 (5.5x) | **1271** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.018 (3.0x) | 0.016 (2.7x) | 0.628 (104.7x) | **0.006** | 6.10 (1017.2x) |  |
| indexed range, limit 50, inserts beside | 0.110 (2.6x) | 0.087 (2.0x) | 1.97 (45.8x) | **0.043** | 12.84 (298.6x) |  |
| row by primary key, updates beside | 0.017 (2.8x) | 0.017 (2.8x) | 0.675 (112.5x) | **0.006** | 53.87 (8978.9x) |  |
| group by 10 integers, inserts beside | 191 (45.9x) | **4.17** | 7.17 (1.7x) | 80.19 (19.2x) | 17.99 (4.3x) |  |
| sum of one column, updates beside | 176 (70.3x) | **2.50** | **2.59** | 45.54 (18.2x) | 58.16 (23.3x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.029; 197/s | 0.027; 197/s | 1.17; 197/s | 0.013; 164/s | 7.39; 159/s |
| indexed range, limit 50, inserts beside | 0.143; 197/s | 0.120; 197/s | 2.81; 197/s | 0.069; 197/s | 14.71; 78/s |
| row by primary key, updates beside | 0.024; 197/s | 0.024; 196/s | 1.18; 197/s | 0.012; 197/s | 55.82; 19/s |
| group by 10 integers, inserts beside | 193; 197/s | 4.29; 197/s | 8.53; 197/s | 80.77; 197/s | 21.39; 56/s |
| sum of one column, updates beside | 178; 197/s | 2.64; 197/s | 2.99; 197/s | 46.15; 197/s | 85.45; 17/s |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 13.92 | 198 | 396 |
| rizzdb-column | 11.93 | 178 | 251 |
| duckdb | 23.41 | 499 | 196 |
| sqlite | 131 | 56 | 153 |
| clickhouse | 57.93 | 894 | 124 |

**Persistent disk (`pd-balanced`)**

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | 0.308 (1.1x) | **0.280** | 1.99 (7.1x) | 0.574 (2.0x) | 1.66 (5.9x) | yes |
| insert 1000 rows in one statement | 7.12 (1.6x) | 7.07 (1.6x) | 110 (25.3x) | 98.16 (22.6x) | **4.33** | yes |
| insert 5000 rows in one statement | 37.38 (2.4x) | 37.87 (2.5x) | 624 (40.7x) | 628 (40.9x) | **15.35** | yes |
| update a row by key, a commit each | **0.344** | 0.363 (1.1x) | 2.45 (7.1x) | 0.379 (1.1x) | 586 (1704.7x) | yes |
| update 1 % of the rows by a predicate | 317 (24.1x) | 116 (8.8x) | **13.14** | 1513 (115.2x) | 834 (63.5x) | yes |
| delete a row by key, a commit each | **0.312** | 0.339 (1.1x) | 1.70 (5.5x) | 0.372 (1.2x) | 668 (2136.9x) | yes |
| delete 1 % of the rows by a predicate | 412 (6.0x) | 219 (3.2x) | **68.89** | 1880 (27.3x) | 473 (6.9x) | yes |
| bulk load of the three tables | 14480 (11.9x) | 21334 (17.5x) | 3580 (2.9x) | 7439 (6.1x) | **1217** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.018 (3.0x) | 0.016 (2.7x) | 0.620 (103.3x) | **0.006** | 5.98 (996.1x) |  |
| indexed range, limit 50, inserts beside | 0.109 (2.5x) | 0.088 (2.0x) | 1.96 (45.7x) | **0.043** | 12.11 (281.5x) |  |
| row by primary key, updates beside | 0.017 (2.8x) | 0.017 (2.8x) | 0.658 (109.7x) | **0.006** | 455 (75912.0x) |  |
| group by 10 integers, inserts beside | 193 (47.0x) | **4.11** | 6.83 (1.7x) | 80.71 (19.6x) | 16.62 (4.0x) |  |
| sum of one column, updates beside | 175 (69.2x) | **2.53** | **2.54** | 45.79 (18.1x) | 496 (195.9x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.028; 197/s | 0.026; 197/s | 1.61; 197/s | 0.014; 196/s | 7.03; 164/s |
| indexed range, limit 50, inserts beside | 0.140; 197/s | 0.130; 197/s | 3.26; 197/s | 0.069; 197/s | 14.57; 82/s |
| row by primary key, updates beside | 0.027; 197/s | 0.023; 196/s | 1.84; 197/s | 0.011; 197/s | 979; 2/s |
| group by 10 integers, inserts beside | 196; 197/s | 4.19; 197/s | 7.92; 197/s | 82.11; 197/s | 18.38; 60/s |
| sum of one column, updates beside | 176; 197/s | 2.72; 197/s | 3.07; 197/s | 46.02; 197/s | 625; 2/s |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 18.27 | 199 | 396 |
| rizzdb-column | 16.10 | 179 | 252 |
| duckdb | 22.93 | 516 | 196 |
| sqlite | 743 | 56 | 153 |
| clickhouse | 63.52 | 856 | 124 |

Reading the tables:

- **A single-row commit is the fastest of the five on both disks:** 0.12 to 0.19 ms on the
  NVMe SSD, 0.28 to 0.36 ms on the persistent disk, level with SQLite (WAL,
  `synchronous=FULL`) on updates and deletes, twice as fast on inserts, 5 to 12 times
  ahead of DuckDB. ClickHouse does not sync an insert and rewrites parts for an update.
- **A statement of 1000 to 5000 rows:** 1.5 to 2.5 times behind ClickHouse, 10 to 40 times
  ahead of DuckDB and SQLite.
- **A predicate's UPDATE and DELETE:** column-primary 3 to 10 times behind DuckDB, ahead
  of SQLite and ClickHouse; row-primary 6 to 28 times behind DuckDB (the scan, gap 1).
- **The bulk load is the largest write gap:** 14.5 s and 20 to 21 s against 1.2 s
  (ClickHouse), 3.4 s (DuckDB), 7 s (SQLite): ISS-0123.
- **Reads beside a writer keep their times** (197 writes a second beside every read, the
  99th percentile within 1.6 times the median); ClickHouse's updates stall its reads.
- The session's single-row figures above were the disk, as said there; the other rows
  agree with the session's within a fifth.

### Bench VM again, after ISS-0128, ISS-0093, ISS-0082, ISS-0100, ISS-0101, ISS-0125, ISS-0123 and ISS-0129 (2026-12-06)

- Run `compare-write-20261206-cfd822f-1` (GitHub Actions `bench.yml` run `47665687331`),
  suite `compare-write`, commit `cfd822f`: same `c3-standard-4-lssd` VM (4 vCPU, 16 GiB),
  1M rows, one run. `mixed` now uses a 2048-key pool instead of 32 (ISS-0129).
- `fio` (4 KiB written + `fdatasync`), ms: local NVMe SSD median 0.076, mean 0.144;
  `pd-balanced` median 0.905, mean 0.984.

**Local NVMe SSD**

#### scan

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| sum of one column | 173 (142.4x) | 1.80 (1.5x) | **1.22** | 44.93 (37.0x) | 6.91 (5.7x) | yes |
| sum of three columns | 209 (64.1x) | 4.86 (1.5x) | **3.27** | 131 (40.2x) | 15.98 (4.9x) | yes |
| filter 0.01 % | 208 (5200.9x) | 1.98 (49.6x) | 2.03 (50.8x) | **0.040** | 7.31 (182.8x) | yes |
| filter 1 % | 208 (78.7x) | **2.72** | **2.65** | 14.38 (5.4x) | 10.48 (4.0x) | yes |
| filter 10 % | 210 (77.9x) | 3.28 (1.2x) | **2.70** | 147 (54.3x) | 10.46 (3.9x) | yes |
| filter 50 % | 221 (77.8x) | 5.71 (2.0x) | **2.83** | 732 (258.4x) | 10.72 (3.8x) | yes |
| two predicates | 230 (86.4x) | 5.46 (2.1x) | **2.66** | 76.85 (28.8x) | 7.82 (2.9x) | yes |
| text equality | 296 (48.9x) | **6.05** | 6.67 (1.1x) | 90.41 (14.9x) | 19.74 (3.3x) | yes |
| LIKE on a long text | 288 (162.1x) | 8.04 (4.5x) | 35.36 (19.9x) | 119 (67.3x) | **1.78** | yes |
| group by 10 integers | 191 (57.1x) | **3.34** | 5.33 (1.6x) | 78.30 (23.4x) | 14.96 (4.5x) | yes |
| group by 5 texts | 344 (54.6x) | 7.21 (1.1x) | **6.29** | 372 (59.1x) | 26.94 (4.3x) | yes |
| group by 1000 texts | 334 (50.5x) | 8.05 (1.2x) | **6.61** | 468 (70.7x) | 17.66 (2.7x) | yes |
| group by 100k integers, top 10 | 261 (12.2x) | 42.99 (2.0x) | **22.50** | 498 (23.2x) | **21.48** | yes |
| group by two keys | 376 (27.0x) | 27.51 (2.0x) | **13.94** | 2045 (146.7x) | 47.34 (3.4x) | yes |
| top 10 by a column | 191 (58.3x) | 4.26 (1.3x) | **3.27** | 96.02 (29.4x) | 7.63 (2.3x) | yes |
| count distinct | 165 (170.7x) | 3.37 (3.5x) | 5.33 (5.5x) | **0.964** | 7.24 (7.5x) | yes |
| join to 1000 rows, group | 196 (22.5x) | 9.80 (1.1x) | **8.70** | 1531 (176.1x) | 27.21 (3.1x) | yes |
| join to 100k rows, group | 245 (10.2x) | 31.87 (1.3x) | **24.03** | 1013 (42.2x) | 55.07 (2.3x) | yes |
| filtered join | 204 (65.1x) | **3.13** | 4.85 (1.5x) | 140 (44.8x) | 14.77 (4.7x) | yes |

#### serving

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key | 0.036 (1.2x) | 1.48 (47.7x) | 0.980 (31.6x) | **0.031** | 4.50 (145.1x) | yes |
| three columns by primary key | **0.011** | **0.011** | 0.380 (34.5x) | 0.012 (1.1x) | 2.17 (197.1x) | yes |
| indexed equality, limit 20 | 0.150 (3.8x) | **0.039** | 1.57 (40.3x) | 0.077 (2.0x) | 3.97 (101.7x) | yes |
| indexed range, limit 50 | 0.105 (1.7x) | 0.155 (2.5x) | 1.85 (29.3x) | **0.063** | 9.46 (150.2x) | yes |
| filter, top 24 by amount | 0.067 (2.1x) | 0.064 (2.0x) | 6.18 (193.3x) | **0.032** | 16.95 (529.8x) | yes |
| ten rows by key list | 0.177 (4.8x) | 0.109 (2.9x) | 0.742 (20.1x) | **0.037** | 3.56 (96.2x) | yes |
| row joined to its dimension | 0.043 (2.0x) | 0.034 (1.5x) | 0.842 (38.3x) | **0.022** | 3.63 (165.0x) | yes |
| indexed equality, aggregate | 5.41 (14.2x) | **0.382** | 2.67 (7.0x) | 1.34 (3.5x) | 11.84 (31.0x) | yes |

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.088** | **0.088** | 1.39 (15.8x) | 0.241 (2.7x) | 1.64 (18.6x) | yes |
| insert 1000 rows in one statement | 6.11 (1.4x) | 6.06 (1.4x) | 119 (27.7x) | 64.67 (15.1x) | **4.28** | yes |
| insert 5000 rows in one statement | 32.83 (2.1x) | 34.61 (2.3x) | 633 (41.3x) | 163 (10.6x) | **15.30** | yes |
| update a row by key, a commit each | **0.107** | 0.128 (1.2x) | 1.79 (16.7x) | 0.152 (1.4x) | 618 (5774.3x) | yes |
| update 1 % of the rows by a predicate | 296 (26.1x) | 58.50 (5.1x) | **11.37** | 239 (21.0x) | 326 (28.7x) | yes |
| delete a row by key, a commit each | **0.109** | **0.107** | 1.05 (9.8x) | 0.190 (1.8x) | 618 (5778.4x) | yes |
| delete 1 % of the rows by a predicate | 328 (4.8x) | 82.34 (1.2x) | **69.02** | 518 (7.5x) | 469 (6.8x) | yes |
| bulk load of the three tables | 4847 (3.8x) | 6616 (5.2x) | 3363 (2.7x) | 6900 (5.4x) | **1266** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | **0.017** | **0.017** | 0.618 (36.4x) | 0.025 (1.5x) | 6.31 (371.4x) |  |
| indexed range, limit 50, inserts beside | 0.132 (2.2x) | 0.092 (1.5x) | 1.94 (32.4x) | **0.060** | 13.07 (217.9x) |  |
| row by primary key, updates beside | 0.019 (1.1x) | **0.017** | 0.689 (40.5x) | 0.025 (1.5x) | 56.09 (3299.6x) |  |
| group by 10 integers, inserts beside | 187 (47.8x) | **3.90** | 7.18 (1.8x) | 81.01 (20.8x) | 17.77 (4.6x) |  |
| sum of one column, updates beside | 170 (69.1x) | **2.46** | **2.46** | 45.86 (18.7x) | 56.76 (23.1x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.036; 197/s | 0.034; 197/s | 1.14; 197/s | 0.051; 186/s | 7.58; 154/s |
| indexed range, limit 50, inserts beside | 0.164; 197/s | 0.124; 197/s | 2.74; 197/s | 0.107; 197/s | 15.07; 76/s |
| row by primary key, updates beside | 0.026; 197/s | 0.025; 197/s | 1.30; 197/s | 0.046; 197/s | 58.20; 18/s |
| group by 10 integers, inserts beside | 190; 197/s | 4.04; 197/s | 8.13; 197/s | 81.86; 197/s | 20.50; 56/s |
| sum of one column, updates beside | 171; 197/s | 2.62; 197/s | 3.04; 197/s | 46.34; 197/s | 82.13; 18/s |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 13.67 | 133 | 396 |
| rizzdb-column | 11.39 | 135 | 251 |
| duckdb | 23.23 | 510 | 196 |
| sqlite | 120 | 56 | 153 |
| clickhouse | 60.18 | 875 | 124 |

**Persistent disk (`pd-balanced`)**

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.379** | **0.395** | 2.12 (5.6x) | 0.685 (1.8x) | 1.84 (4.9x) | yes |
| insert 1000 rows in one statement | 7.62 (1.5x) | 7.40 (1.5x) | 120 (24.0x) | 98.17 (19.7x) | **4.99** | yes |
| insert 5000 rows in one statement | 42.81 (2.7x) | 43.05 (2.7x) | 649 (40.5x) | 623 (38.9x) | **16.01** | yes |
| update a row by key, a commit each | **0.380** | 0.416 (1.1x) | 2.75 (7.2x) | **0.392** | 684 (1803.2x) | yes |
| update 1 % of the rows by a predicate | 303 (22.4x) | 62.44 (4.6x) | **13.50** | 1513 (112.1x) | 696 (51.5x) | yes |
| delete a row by key, a commit each | 0.379 (1.1x) | **0.360** | 1.86 (5.2x) | 0.447 (1.2x) | 598 (1660.4x) | yes |
| delete 1 % of the rows by a predicate | 342 (4.8x) | 87.10 (1.2x) | **71.28** | 1880 (26.4x) | 265 (3.7x) | yes |
| bulk load of the three tables | 4901 (3.9x) | 6611 (5.3x) | 4252 (3.4x) | 7517 (6.0x) | **1257** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | **0.017** | **0.017** | 0.641 (37.7x) | 0.025 (1.5x) | 6.59 (387.5x) |  |
| indexed range, limit 50, inserts beside | 0.135 (2.3x) | 0.093 (1.6x) | 2.09 (34.8x) | **0.060** | 13.38 (223.0x) |  |
| row by primary key, updates beside | **0.018** | **0.018** | 0.718 (39.9x) | 0.025 (1.4x) | 849 (47177.1x) |  |
| group by 10 integers, inserts beside | 190 (48.7x) | **3.91** | 7.30 (1.9x) | 81.31 (20.8x) | 17.95 (4.6x) |  |
| sum of one column, updates beside | 170 (70.1x) | **2.43** | **2.51** | 45.59 (18.8x) | 929 (382.5x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.035; 197/s | 0.034; 197/s | 2.06; 197/s | 0.058; 195/s | 7.72; 150/s |
| indexed range, limit 50, inserts beside | 0.182; 197/s | 0.125; 197/s | 3.46; 197/s | 0.107; 196/s | 15.39; 74/s |
| row by primary key, updates beside | 0.027; 197/s | 0.025; 197/s | 2.11; 197/s | 0.049; 196/s | 1078; 1/s |
| group by 10 integers, inserts beside | 192; 197/s | 4.20; 197/s | 8.33; 197/s | 82.05; 196/s | 19.30; 55/s |
| sum of one column, updates beside | 174; 197/s | 2.58; 197/s | 3.03; 197/s | 46.15; 197/s | 1075; 1/s |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 20.02 | 134 | 396 |
| rizzdb-column | 17.13 | 134 | 251 |
| duckdb | 23.35 | 553 | 196 |
| sqlite | 739 | 56 | 153 |
| clickhouse | 59.14 | 839 | 124 |

### Bench VM again, after row-scan & aggregation optimizations (2026-12-06, `a31b43e`)

Run `compare-write-20261206-a31b43e-1` (commit `a31b43e`, `bench.yml` run `47679454077`):
same `c3-standard-4-lssd` VM (`us-central1-a`, 4 vCPU, 15 GiB RAM), `fio` `fdatasync` p50
**98.8 µs** on Local NVMe and **815 µs** on `pd-balanced`. Includes ISS-0107, ISS-0110,
ISS-0119, and ISS-0106 on top of `cfd822f`.

**Local NVMe**

#### scan

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| sum of one column | 119 (96.7x) | 1.78 (1.4x) | **1.23** | 42.91 (34.9x) | 5.94 (4.8x) | yes |
| sum of three columns | 129 (38.9x) | 4.84 (1.5x) | **3.31** | 130 (39.2x) | 14.36 (4.3x) | yes |
| filter 0.01 % | 121 (3034.8x) | 1.94 (48.4x) | 2.03 (50.6x) | **0.040** | 6.32 (158.1x) | yes |
| filter 1 % | 122 (46.1x) | **2.64** | **2.68** | 11.68 (4.4x) | 9.34 (3.5x) | yes |
| filter 10 % | 127 (46.3x) | 3.72 (1.4x) | **2.73** | 132 (48.5x) | 9.49 (3.5x) | yes |
| filter 50 % | 146 (51.1x) | 5.43 (1.9x) | **2.86** | 665 (232.6x) | 9.87 (3.5x) | yes |
| two predicates | 133 (49.7x) | 5.47 (2.1x) | **2.67** | 76.07 (28.5x) | 7.08 (2.7x) | yes |
| text equality | 158 (26.5x) | **5.96** | 6.67 (1.1x) | 90.14 (15.1x) | 18.46 (3.1x) | yes |
| LIKE on a long text | 166 (94.4x) | 7.14 (4.0x) | 34.95 (19.8x) | 120 (68.1x) | **1.76** | yes |
| group by 10 integers | 124 (37.1x) | **3.34** | 5.25 (1.6x) | 77.47 (23.2x) | 13.58 (4.1x) | yes |
| group by 5 texts | 175 (28.7x) | 7.31 (1.2x) | **6.10** | 370 (60.7x) | 25.63 (4.2x) | yes |
| group by 1000 texts | 183 (28.1x) | 8.16 (1.3x) | **6.50** | 464 (71.5x) | 16.40 (2.5x) | yes |
| group by 100k integers, top 10 | 147 (7.3x) | **21.02** | 21.29 (1.1x) | 496 (24.5x) | **20.21** | yes |
| group by two keys | 178 (20.0x) | **8.90** | 13.35 (1.5x) | 1966 (220.8x) | 47.16 (5.3x) | yes |
| top 10 by a column | 124 (38.3x) | 4.25 (1.3x) | **3.25** | 95.42 (29.4x) | 6.96 (2.1x) | yes |
| count distinct | 110 (113.5x) | 3.37 (3.5x) | 5.26 (5.4x) | **0.966** | 6.88 (7.1x) | yes |
| join to 1000 rows, group | 133 (17.0x) | 9.76 (1.3x) | **7.80** | 1455 (186.4x) | 26.00 (3.3x) | yes |
| join to 100k rows, group | 162 (7.4x) | 27.60 (1.3x) | **21.95** | 1012 (46.1x) | 51.83 (2.4x) | yes |
| filtered join | 123 (39.9x) | **3.09** | 4.00 (1.3x) | 130 (42.3x) | 13.22 (4.3x) | yes |

#### serving

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key | 0.036 (1.2x) | 1.49 (48.2x) | 0.977 (31.5x) | **0.031** | 4.16 (134.3x) | yes |
| three columns by primary key | **0.011** | **0.011** | 0.380 (34.5x) | 0.012 (1.1x) | 2.17 (197.5x) | yes |
| indexed equality, limit 20 | 0.143 (3.9x) | **0.037** | 1.58 (42.7x) | 0.070 (1.9x) | 4.02 (108.6x) | yes |
| indexed range, limit 50 | 0.106 (1.6x) | 0.157 (2.3x) | 1.88 (28.1x) | **0.067** | 8.68 (129.5x) | yes |
| filter, top 24 by amount | 0.075 (2.5x) | 0.067 (2.2x) | 6.13 (204.3x) | **0.030** | 15.45 (515.0x) | yes |
| ten rows by key list | 0.177 (4.8x) | 0.109 (2.9x) | 0.758 (20.5x) | **0.037** | 3.45 (93.1x) | yes |
| row joined to its dimension | 0.043 (2.0x) | 0.034 (1.5x) | 0.847 (38.5x) | **0.022** | 3.53 (160.3x) | yes |
| indexed equality, aggregate | 5.15 (13.3x) | **0.388** | 2.67 (6.9x) | 1.31 (3.4x) | 10.84 (27.9x) | yes |

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.104** | **0.104** | 1.33 (12.8x) | 0.223 (2.1x) | 1.65 (15.8x) | yes |
| insert 1000 rows in one statement | 6.12 (1.4x) | 6.26 (1.5x) | 106 (24.6x) | 51.42 (12.0x) | **4.30** | yes |
| insert 5000 rows in one statement | 30.87 (2.0x) | 33.45 (2.2x) | 579 (37.9x) | 154 (10.1x) | **15.27** | yes |
| update a row by key, a commit each | **0.117** | 0.162 (1.4x) | 1.79 (15.3x) | 0.127 (1.1x) | 577 (4930.2x) | yes |
| update 1 % of the rows by a predicate | 286 (26.0x) | 50.66 (4.6x) | **11.01** | 228 (20.7x) | 573 (52.0x) | yes |
| delete a row by key, a commit each | **0.121** | **0.116** | 1.15 (9.9x) | 0.150 (1.3x) | 627 (5429.8x) | yes |
| delete 1 % of the rows by a predicate | 317 (4.8x) | 74.16 (1.1x) | **65.75** | 499 (7.6x) | 815 (12.4x) | yes |
| bulk load of the three tables | 4617 (3.6x) | 6709 (5.3x) | 3335 (2.6x) | 7071 (5.5x) | **1275** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.017 (1.1x) | **0.016** | 0.611 (38.2x) | 0.024 (1.5x) | 5.80 (362.5x) |  |
| indexed range, limit 50, inserts beside | 0.127 (2.2x) | 0.090 (1.6x) | 1.85 (31.9x) | **0.058** | 11.71 (201.8x) |  |
| row by primary key, updates beside | 0.018 (1.1x) | **0.017** | 0.652 (38.4x) | 0.024 (1.4x) | 51.25 (3014.8x) |  |
| group by 10 integers, inserts beside | 122 (31.6x) | **3.88** | 7.21 (1.9x) | 80.26 (20.7x) | 15.93 (4.1x) |  |
| sum of one column, updates beside | 118 (49.3x) | **2.38** | **2.48** | 44.64 (18.7x) | 54.28 (22.8x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.034; 197/s | 0.033; 197/s | 0.984; 197/s | 0.049; 197/s | 7.03; 167/s |
| indexed range, limit 50, inserts beside | 0.158; 197/s | 0.125; 197/s | 2.39; 197/s | 0.106; 197/s | 13.45; 85/s |
| row by primary key, updates beside | 0.026; 197/s | 0.025; 197/s | 1.44; 197/s | 0.044; 197/s | 59.84; 19/s |
| group by 10 integers, inserts beside | 123; 197/s | 3.96; 197/s | 8.05; 197/s | 81.02; 197/s | 17.38; 62/s |
| sum of one column, updates beside | 120; 197/s | 2.54; 197/s | 3.15; 197/s | 45.00; 197/s | 79.84; 18/s |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 13.90 | 134 | 396 |
| rizzdb-column | 11.74 | 135 | 251 |
| duckdb | 23.51 | 523 | 196 |
| sqlite | 167 | 56 | 153 |
| clickhouse | 60.26 | 919 | 124 |

**Persistent disk (`pd-balanced`)**

#### write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.328** | **0.312** | 2.10 (6.7x) | 0.557 (1.8x) | 1.65 (5.3x) | yes |
| insert 1000 rows in one statement | 7.31 (1.7x) | 7.17 (1.7x) | 107 (24.8x) | 98.12 (22.8x) | **4.30** | yes |
| insert 5000 rows in one statement | 36.12 (2.5x) | 37.22 (2.6x) | 599 (42.3x) | 634 (44.7x) | **14.18** | yes |
| update a row by key, a commit each | **0.324** | 0.394 (1.2x) | 2.52 (7.8x) | 0.348 (1.1x) | 565 (1742.9x) | yes |
| update 1 % of the rows by a predicate | 285 (22.7x) | 53.02 (4.2x) | **12.56** | 1513 (120.4x) | 215 (17.2x) | yes |
| delete a row by key, a commit each | **0.307** | **0.320** | 1.77 (5.8x) | 0.452 (1.5x) | 582 (1893.1x) | yes |
| delete 1 % of the rows by a predicate | 316 (4.7x) | 74.25 (1.1x) | **67.50** | 1884 (27.9x) | 399 (5.9x) | yes |
| bulk load of the three tables | 4432 (3.6x) | 6427 (5.2x) | 3572 (2.9x) | 7398 (6.0x) | **1242** |  |

#### mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | **0.017** | **0.017** | 0.668 (39.3x) | 0.026 (1.5x) | 6.96 (409.1x) |  |
| indexed range, limit 50, inserts beside | 0.135 (2.2x) | 0.093 (1.5x) | 2.19 (35.4x) | **0.062** | 13.83 (223.0x) |  |
| row by primary key, updates beside | 0.019 (1.1x) | **0.018** | 0.729 (40.5x) | 0.025 (1.4x) | 935 (51965.5x) |  |
| group by 10 integers, inserts beside | 128 (32.1x) | **3.99** | 7.57 (1.9x) | 81.49 (20.4x) | 18.22 (4.6x) |  |
| sum of one column, updates beside | 123 (50.9x) | **2.41** | 2.54 (1.1x) | 45.99 (19.1x) | 60.48 (25.1x) |  |

#### mixed: the reads' 99th percentile (ms) and the writes done a second

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | 0.035; 197/s | 0.035; 197/s | 2.00; 197/s | 0.056; 196/s | 8.20; 140/s |
| indexed range, limit 50, inserts beside | 0.165; 197/s | 0.126; 197/s | 3.48; 197/s | 0.115; 196/s | 15.82; 72/s |
| row by primary key, updates beside | 0.028; 197/s | 0.026; 197/s | 2.12; 197/s | 0.050; 196/s | 965; 1/s |
| group by 10 integers, inserts beside | 131; 197/s | 4.20; 197/s | 7.97; 197/s | 81.84; 196/s | 21.23; 54/s |
| sum of one column, updates beside | 124; 197/s | 2.58; 197/s | 3.75; 197/s | 46.75; 197/s | 86.54; 16/s |

#### operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 18.72 | 134 | 396 |
| rizzdb-column | 16.46 | 133 | 251 |
| duckdb | 23.43 | 486 | 196 |
| sqlite | 738 | 56 | 153 |
| clickhouse | 57.74 | 871 | 124 |

### Bench VM again, after serving point-read optimization and concurrent group-commit benchmarks (2026-12-06, `efcf18a`)

- Run `compare-write-20261206-efcf18a-1` (`bench.yml` run `47694333796`, commit `efcf18a`) on
  `c3-standard-4-lssd` (4 vCPU, 16 GiB RAM). Fio gate: local NVMe `fdatasync` p50 `88.6 µs`,
  `pd-balanced` p50 `954.4 µs`.
- Changes since `a31b43e`: compact zero-copy `RawKeys`/`LazyEntries` blocks, batched
  `TableReader::key_owners` + `Txn::get_many_by_pk_batch` + `will_need_block` hints, and
  zero-`Row` direct columnar projection for format-1 runs (ISS-0098); plus 2, 8 and 32
  concurrent-writer single-row commits in the `write` class (ISS-0126).

#### NVMe — scan

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| sum of one column | 119 (98.3x) | 1.77 (1.5x) | **1.21** | 43.76 (36.3x) | 6.36 (5.3x) | yes |
| sum of three columns | 129 (39.4x) | 4.76 (1.5x) | **3.26** | 130 (39.8x) | 15.69 (4.8x) | yes |
| filter 0.01 % | 122 (3201.3x) | 1.95 (51.4x) | 2.04 (53.7x) | **0.038** | 7.29 (191.7x) | yes |
| filter 1 % | 122 (45.8x) | **2.70** | **2.67** | 13.19 (4.9x) | 9.88 (3.7x) | yes |
| filter 10 % | 127 (47.1x) | 3.29 (1.2x) | **2.71** | 141 (52.2x) | 9.90 (3.7x) | yes |
| filter 50 % | 147 (51.3x) | 5.56 (1.9x) | **2.86** | 701 (245.2x) | 10.31 (3.6x) | yes |
| two predicates | 131 (49.2x) | 5.65 (2.1x) | **2.67** | 76.72 (28.7x) | 7.52 (2.8x) | yes |
| text equality | 157 (25.5x) | **6.15** | 6.70 (1.1x) | 90.53 (14.7x) | 19.77 (3.2x) | yes |
| LIKE on a long text | 165 (92.8x) | 7.95 (4.5x) | 35.33 (19.9x) | 120 (67.8x) | **1.77** | yes |
| group by 10 integers | 123 (36.2x) | **3.40** | 5.18 (1.5x) | 78.10 (22.9x) | 14.26 (4.2x) | yes |
| group by 5 texts | 177 (28.5x) | 7.16 (1.2x) | **6.21** | 372 (60.0x) | 26.99 (4.3x) | yes |
| group by 1000 texts | 183 (27.6x) | 8.01 (1.2x) | **6.62** | 468 (70.7x) | 17.10 (2.6x) | yes |
| group by 100k integers, top 10 | 149 (6.9x) | **22.31** | **22.09** | 496 (23.0x) | **21.60** | yes |
| group by two keys | 182 (20.9x) | **8.71** | 13.57 (1.6x) | 2039 (234.1x) | 47.12 (5.4x) | yes |
| top 10 by a column | 124 (38.6x) | 4.23 (1.3x) | **3.22** | 95.80 (29.8x) | 7.31 (2.3x) | yes |
| count distinct | 110 (113.8x) | 3.35 (3.4x) | 5.23 (5.4x) | **0.971** | 6.99 (7.2x) | yes |
| join to 1000 rows, group | 133 (16.7x) | 9.58 (1.2x) | **7.97** | 1543 (193.5x) | 26.83 (3.4x) | yes |
| join to 100k rows, group | 165 (7.2x) | 30.26 (1.3x) | **23.08** | 1017 (44.1x) | 53.52 (2.3x) | yes |
| filtered join | 124 (39.9x) | **3.10** | 4.13 (1.3x) | 138 (44.4x) | 14.48 (4.7x) | yes |

#### NVMe — serving

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key | 0.036 (1.2x) | 1.49 (48.1x) | 0.975 (31.5x) | **0.031** | 4.38 (141.3x) | yes |
| three columns by primary key | **0.011** | **0.011** | 0.375 (34.1x) | 0.012 (1.1x) | 2.27 (205.9x) | yes |
| indexed equality, limit 20 | 0.136 (3.6x) | **0.038** | 1.59 (41.8x) | 0.077 (2.0x) | 4.09 (107.6x) | yes |
| indexed range, limit 50 | 0.095 (1.4x) | 0.157 (2.4x) | 1.91 (29.0x) | **0.066** | 9.16 (138.8x) | yes |
| filter, top 24 by amount | 0.061 (2.0x) | 0.066 (2.1x) | 6.07 (195.9x) | **0.031** | 16.70 (538.8x) | yes |
| ten rows by key list | 0.165 (4.5x) | 0.104 (2.8x) | 0.746 (20.2x) | **0.037** | 3.55 (95.9x) | yes |
| row joined to its dimension | 0.041 (1.8x) | 0.035 (1.5x) | 0.842 (36.6x) | **0.023** | 3.62 (157.4x) | yes |
| indexed equality, aggregate | 4.52 (11.7x) | **0.388** | 2.66 (6.8x) | 1.34 (3.4x) | 11.24 (29.0x) | yes |

#### NVMe — write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | **0.088** | 0.102 (1.2x) | 1.34 (15.2x) | 0.230 (2.6x) | 1.62 (18.5x) | yes |
| insert 1000 rows in one statement | 6.33 (1.4x) | 6.33 (1.4x) | 112 (24.8x) | 53.68 (11.9x) | **4.50** | yes |
| insert 5000 rows in one statement | 34.40 (2.2x) | 34.44 (2.2x) | 627 (40.2x) | 151 (9.7x) | **15.60** | yes |
| update a row by key, a commit each | **0.106** | 0.158 (1.5x) | 1.83 (17.3x) | 0.126 (1.2x) | 591 (5574.5x) | yes |
| update 1 % of the rows by a predicate | 291 (25.2x) | 59.68 (5.2x) | **11.57** | 224 (19.3x) | 634 (54.8x) | yes |
| delete a row by key, a commit each | **0.106** | **0.102** | 1.21 (11.9x) | 0.149 (1.5x) | 643 (6306.3x) | yes |
| delete 1 % of the rows by a predicate | 332 (4.9x) | 84.34 (1.2x) | **68.16** | 507 (7.4x) | 404 (5.9x) | yes |
| insert a row, 2 writers at once | 0.202 (1.2x) | **0.171** | 1.42 (8.3x) | 0.353 (2.1x) | 3.43 (20.0x) |  |
| insert a row, 8 writers at once | 0.239 (1.2x) | 0.232 (1.2x) | 5.19 (26.9x) | **0.193** | 14.66 (75.9x) |  |
| insert a row, 32 writers at once | 0.574 (2.9x) | 0.535 (2.7x) | 24.82 (125.4x) | **0.198** | 61.30 (309.6x) |  |
| bulk load of the three tables | 4766 (3.8x) | 6245 (5.0x) | 3376 (2.7x) | 7215 (5.7x) | **1256** |  |

#### NVMe — write: concurrent commits (rows/s; p99 ms)

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| insert a row, 2 writers at once | 5484/s; 4.98 ms | **9995/s**; 2.19 ms | 1297/s; 3.04 ms | 2713/s; 4.55 ms | 565/s; 4.51 ms |
| insert a row, 8 writers at once | 25779/s; 2.26 ms | **29674/s**; 2.20 ms | 1497/s; 9.24 ms | 3289/s; 32.88 ms | 543/s; 15.81 ms |
| insert a row, 32 writers at once | **44697/s**; 2.28 ms | **44765/s**; 2.32 ms | 1304/s; 51.91 ms | 3088/s; 90.46 ms | 517/s; 86.15 ms |

#### NVMe — mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | **0.017** | **0.017** | 0.625 (36.8x) | 0.025 (1.5x) | 6.12 (359.9x) |  |
| indexed range, limit 50, inserts beside | 0.110 (1.8x) | 0.092 (1.5x) | 2.04 (34.0x) | **0.060** | 12.69 (211.5x) |  |
| row by primary key, updates beside | **0.018** | **0.018** | 0.648 (36.0x) | 0.025 (1.4x) | 599 (33265.8x) |  |
| group by 10 integers, inserts beside | 126 (31.9x) | **3.96** | 6.93 (1.8x) | 80.53 (20.4x) | 17.27 (4.4x) |  |
| sum of one column, updates beside | 122 (50.3x) | **2.42** | **2.52** | 45.38 (18.7x) | 717 (296.1x) |  |

#### NVMe — operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 14.98 | 115 | 396 |
| rizzdb-column | 11.70 | 140 | 251 |
| duckdb | 23.10 | 501 | 196 |
| sqlite | 142 | 65 | 153 |
| clickhouse | 62.68 | 868 | 124 |

#### `pd-balanced` — write

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| insert a row, a commit each | 0.310 (1.1x) | **0.290** | 2.08 (7.2x) | 0.510 (1.8x) | 1.66 (5.7x) | yes |
| insert 1000 rows in one statement | 7.52 (1.7x) | 7.56 (1.7x) | 117 (26.5x) | 97.98 (22.3x) | **4.39** | yes |
| insert 5000 rows in one statement | 40.65 (2.7x) | 40.95 (2.7x) | 636 (42.2x) | 627 (41.6x) | **15.08** | yes |
| update a row by key, a commit each | **0.309** | 0.383 (1.2x) | 2.60 (8.4x) | 0.347 (1.1x) | 587 (1895.6x) | yes |
| update 1 % of the rows by a predicate | 294 (22.2x) | 60.23 (4.6x) | **13.22** | 1513 (114.5x) | 652 (49.3x) | yes |
| delete a row by key, a commit each | 0.327 (1.1x) | **0.288** | 1.80 (6.2x) | 0.356 (1.2x) | 619 (2147.2x) | yes |
| delete 1 % of the rows by a predicate | 329 (4.7x) | 86.22 (1.2x) | **69.70** | 1879 (27.0x) | 637 (9.1x) | yes |
| insert a row, 2 writers at once | 0.625 (1.6x) | 0.619 (1.6x) | 2.36 (6.2x) | **0.382** | 3.42 (9.0x) |  |
| insert a row, 8 writers at once | 0.675 (1.7x) | 0.647 (1.6x) | 9.93 (25.1x) | **0.396** | 14.43 (36.5x) |  |
| insert a row, 32 writers at once | 0.796 (1.9x) | 0.841 (2.0x) | 42.74 (102.0x) | **0.419** | 60.46 (144.3x) |  |
| bulk load of the three tables | 4482 (3.6x) | 6290 (5.1x) | 4129 (3.3x) | 7638 (6.2x) | **1240** |  |

#### `pd-balanced` — write: concurrent commits (rows/s; p99 ms)

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse |
| --- | --- | --- | --- | --- | --- |
| insert a row, 2 writers at once | **3014/s**; 1.76 ms | **3059/s**; 1.24 ms | 827/s; 3.19 ms | 2500/s; 4.47 ms | 567/s; 4.45 ms |
| insert a row, 8 writers at once | **11816/s**; 0.842 ms | **11949/s**; 0.982 ms | 792/s; 24.09 ms | 1598/s; 50.55 ms | 551/s; 15.60 ms |
| insert a row, 32 writers at once | **37362/s**; 1.85 ms | **35618/s**; 2.11 ms | 722/s; 162 ms | 1303/s; 259 ms | 524/s; 88.80 ms |

#### `pd-balanced` — mixed

| query | rizzdb-row | rizzdb-column | duckdb | sqlite | clickhouse | rows agree |
| --- | --- | --- | --- | --- | --- | --- |
| row by primary key, inserts beside | **0.017** | **0.017** | 0.629 (37.0x) | 0.025 (1.5x) | 5.97 (350.9x) |  |
| indexed range, limit 50, inserts beside | 0.108 (1.8x) | 0.091 (1.5x) | 1.90 (32.3x) | **0.059** | 11.97 (202.8x) |  |
| row by primary key, updates beside | **0.017** | **0.017** | 0.643 (37.8x) | 0.024 (1.4x) | 53.85 (3167.4x) |  |
| group by 10 integers, inserts beside | 125 (32.2x) | **3.88** | 6.85 (1.8x) | 80.74 (20.8x) | 16.27 (4.2x) |  |
| sum of one column, updates beside | 119 (49.5x) | **2.41** | **2.49** | 45.28 (18.8x) | 490 (203.4x) |  |

#### `pd-balanced` — operation

| engine | open (ms) | peak memory (MiB) | on disk (MiB) |
| --- | --- | --- | --- |
| rizzdb-row | 21.79 | 115 | 396 |
| rizzdb-column | 18.56 | 139 | 251 |
| duckdb | 23.09 | 502 | 196 |
| sqlite | 739 | 66 | 153 |
| clickhouse | 64.76 | 879 | 124 |

## Where RizzDB stands

As of 2026-12-06 (`compare-write-20261206-efcf18a-1` above; the first results' standing is
in "Changes since the first results").

- **Serving reads through a key or an index: in SQLite's class** (0.011 to 0.165 ms; ahead of
  SQLite on projected point reads at 0.011 ms, indexed equality limit 20 at 0.038 ms, and
  indexed equality aggregate at 0.388 ms; row-primary `indexed equality, aggregate` dropped to
  4.52 ms under ISS-0098) **and 10 to 100 times ahead of DuckDB and ClickHouse.** A full
  16-column row by key from a column-primary table fell from 5.10 to 1.49 ms (ISS-0093).
- **Durable writes, group commit, and mixed reads/writes: the fastest of the five** on both
  NVMe (0.088 to 0.158 ms single-row commits) and `pd-balanced` (0.288 to 0.383 ms). With 32
  concurrent writers committing individual rows (ISS-0126), RizzDB's WAL group commit sustains
  **44,765 rows/s (p99 2.3 ms) on NVMe** and **37,362 rows/s (p99 1.85 ms) on `pd-balanced`**
  — 14.5x–28.7x higher throughput and 39x–140x lower p99 latency than SQLite (3,088/s at
  90.5 ms NVMe; 1,303/s at 259 ms PD) and 34x–52x higher throughput than DuckDB. Under the
  2048-key mixed load, RizzDB leads all five engines on both point reads beside inserts/updates
  (0.017–0.018 ms, p99 0.025–0.034 ms at 197 writes/s) and analytical scans beside writers
  (2.41–3.96 ms).
- **Analytic scans on column-primary tables: ahead of DuckDB on 9 of 19 statements and
  within 1.2–2.1x on the rest** (including `group by two keys` at 8.71 ms vs DuckDB's 13.57 ms,
  `group by 100k integers, top 10` at 22.31 ms vs DuckDB's 22.09 ms, `LIKE` on a long text at
  7.95 ms vs DuckDB's 35.33 ms, and `COUNT(DISTINCT)` at 3.35 ms vs DuckDB's 5.23 ms), 2 to 5
  times ahead of ClickHouse, 10 to 250 times ahead of SQLite.
- **Row-primary tables, the default, scan 1M rows in 110 to 183 ms** (down from 165–376 ms
  after ISS-0107 + ISS-0110, and down from 2500–3600 ms at the first run): now faster than
  SQLite on 11 of 19 scan statements (filters >= 10 %, `GROUP BY` on texts and two keys,
  100k grouping, and all three joins), and 1.3–2.8x behind SQLite on simple integer aggregates.
- **Bulk load: faster than SQLite on both storages** (4.77 s row / 6.25 s column vs SQLite
  7.22 s on NVMe; 4.48 s / 6.29 s vs SQLite 7.64 s on `pd-balanced`), 1.1–1.9x behind
  DuckDB (3.38–4.13 s) and 3.6–5.1x behind ClickHouse (1.24–1.26 s).
- **Predicate UPDATE and DELETE (1 % of 1M rows):** column-primary 59.7 ms UPDATE (5.2x
  behind DuckDB, 3.8x–25x ahead of SQLite) and 84.3 ms DELETE (1.2x of DuckDB, 6.0x–22x
  ahead of SQLite); row-primary 291–332 ms.
- **Memory:** 115 MiB row / 139–140 MiB column peak over all four classes (down from 178–199
  MiB; DuckDB 501–502, ClickHouse 868–879, SQLite 65–66). **Disk:** 251 MiB column / 396 MiB
  row. **Open:** 11.7 to 21.8 ms, the fastest.

Binaries stay on the system allocator (ADR-0045, ISS-0118); multi-core parallel execution for
analytical scans is deferred to MS-0010 (ISS-0016); the standing PostgreSQL comparison
(ISS-0013) waits on MS-0007's wire server.

## The gaps, and what the references do

Ordered by the size of the gap times how common the workload is. "Reference" paths are under
`refs/` (`scripts/fetch-refs.py`). The figures quoted in this section are the session's (the
engines' CPU cost); the job's are in the tables above and give the same ratios within a
factor of two, except where noted.

### 1. A scan of a row-primary table decodes every row (the default storage)

- **Measured:** every scan query on `rizzdb-row` takes 2.5–3.3 s for 1M rows, whatever it
  reads: about 2.6 µs a row, 100–1000 times the column-primary table and 3–80 times SQLite,
  which is also a row store. A filter on an indexed prefix that is not sargable for the plan
  (`dim_id = k` with an aggregate) takes 18 ms against 0.5 ms. The process peaks at 230 MiB
  against 43 MiB.
- **Why:** a row-primary table has no columnar form; a scan decodes each full row into values
  and builds the batch from them, wide columns included.
- **References:** SQLite decodes a record lazily: the header gives each column's offset and
  only the columns the statement reads are decoded (`sqlite/src/vdbeaux.c`,
  `sqlite3VdbeSerialGet`; `OP_Column` in `vdbe.c`). DuckDB and ClickHouse have one storage and
  it is columnar.
- **In RizzDB:** two separate questions.
  1. The row scan itself: decode only the projected columns of a row (the row format has to
     give a column's offset without decoding its predecessors), and test pushed predicates on
     the encoded row. Expected: near SQLite's figures (30–100 ms for the simple aggregates
     here), a 30–80 times gain for every scan of a row table.
  2. Which storage a table gets by default. Column-primary tables serve the serving class as
     fast as row-primary ones here, except a full row by key (gap 8). That is a product
     decision (ADR-0015) and the user's.
- **Issue:** ISS-0086 (the scan); the default is a question for the user.

### 2. Text columns are scanned, filtered and grouped as one string per row

- **Measured** (column-primary, ms; RizzDB / DuckDB / ClickHouse): text equality 155 / 7.9 /
  23; GROUP BY a text of 5 values 152 / 7.1 / 30; of 1000 values 290 / 8.2 / 20. The same
  GROUP BY on an integer of 10 values takes 10.5 ms: the text costs 15–30 times.
- **Why:** the storage already encodes low-cardinality text as a dictionary
  (`rizzdb-lsm/src/encoding.rs`), but a scan materialises `ColumnVec::Text(Vec<Arc<str>>)`:
  one allocation per row. Filters compare strings per row; GROUP BY hashes and compares
  strings in a `BTreeMap`. `ColumnVec::Dict` exists but no scan produces it.
- **References:** DuckDB keeps a dictionary-compressed segment as a dictionary vector
  (`duckdb/src/storage/compression/dict_fsst.cpp`): a filter is evaluated once per dictionary
  entry and applied to the codes (`planner/table_filter_state.cpp`, `TryFilterDictionary`),
  and the hash aggregate looks each dictionary entry up once and maps codes to groups
  (`execution/aggregate_hashtable.cpp`, `TryAddDictionaryGroups`). ClickHouse's
  `LowCardinality` column does the same as a type (`Columns/ColumnLowCardinality.*`,
  `Interpreters/AggregationMethod.h`, `AggregationMethodSingleLowCardinalityColumn`).
- **In RizzDB:** the scan returns `ColumnVec::Dict` (codes plus the chunk's dictionary) for a
  DICT chunk; a pushed text predicate is evaluated on the dictionary and becomes a code set
  (a chunk whose dictionary has no match is skipped whole); the aggregate maps each chunk's
  dictionary entries to group slots once and then adds by code; text is materialised only
  for the rows the statement returns. Expected: text equality and low-cardinality text GROUP
  BY within 2–3 times of their integer counterparts (150–290 ms → 10–25 ms).
- **Issue:** ISS-0087.

### 3. Only one column's predicate is pushed into the scan; the whole filter is evaluated again

- **Measured** (column-primary / DuckDB / ClickHouse, ms): two predicates 40 / 3.4 / 9.8;
  filter 50 % 20 / 3.1 / 12; filter 10 % 8.6 / 3.2 / 12. One selective integer predicate is
  near the references (2.4 against 2.4 and 8.7 at 0.01 %).
- **Why:** `rizzdb-query/src/plan.rs` (`pushdown_of`) pushes the conjuncts of the first
  usable column only, and the complete `WHERE` is evaluated again on the batch as the
  residual, per row through `Value` for anything but integers.
- **References:** DuckDB evaluates each pushed filter on the column's vector and narrows a
  selection vector that the next column's scan reads (`duckdb/src/storage/table/column_segment.cpp`,
  `row_group.cpp`, `CheckZonemap`); adaptive filter ordering puts the most selective first.
  ClickHouse's `PREWHERE` reads the filter columns first and the remaining columns only for
  the granules that pass (`clickhouse/src/Storages/MergeTree/MergeTreeRangeReader.cpp`).
- **In RizzDB:** push every conjunct of the form column-compared-to-constant, evaluate them
  column by column on the chunk with a shrinking selection, read the other columns for the
  selected rows only, and drop from the residual what the scan has already decided.
  Expected: multi-predicate scans 3–5 times faster; a filter of medium selectivity about
  2 times.
- **Issue:** ISS-0088.

### 4. `LIKE '%text%'` matches character by character through two allocations per row

- **Measured** (ms): 338 column-primary against 45 (DuckDB), 90 (SQLite), 2.7 (ClickHouse).
- **Why:** `rizzdb-query/src/ast.rs` (`sql_like_match`) collects the text and the pattern
  into `Vec<char>` for every row and runs a general matcher; there is no path for the common
  shapes.
- **References:** DuckDB rewrites `%x%`, `x%` and `%x` to `contains`, `prefix` and `suffix`
  (`duckdb/src/optimizer/rule/like_optimizations.cpp`) and searches bytes with `memchr`-based
  code. ClickHouse searches the column's whole byte buffer at once with a substring searcher
  and maps the hits back to rows (`clickhouse/src/Functions/MatchImpl.h`,
  `Common/Volnitsky.h`).
- **In RizzDB:** compile the pattern once per statement into prefix, suffix, substring or a
  general matcher over bytes (UTF-8 makes a byte search of a valid pattern exact); use a
  two-way or `memchr`-driven substring search; with gap 2, a low-cardinality column is
  matched once per dictionary entry. Expected: 338 ms → 30–50 ms (DuckDB's range); ClickHouse's
  figure needs the whole-buffer search over PLAIN chunks, a second step.
- **Issue:** ISS-0089.

### 5. GROUP BY: an ordered map of `Vec<Value>` keys, a full sort before a top-N

- **Measured** (column-primary / DuckDB / ClickHouse, ms): two keys 249 / 13 / 64; 100k
  integer groups with a top 10: 87 / 40 / 28; the join queries with a GROUP BY 31–97 against
  8–28.
- **Why:** the aggregate's typed kernel covers no key or one integer key with COUNT, SUM and
  AVG of integers; a MIN or MAX, a float argument, a text key or a second key falls back to a
  `BTreeMap<Vec<Value>, u32>` with a `Vec<Value>` allocated per row. The result is sorted
  completely by key before an `ORDER BY ... LIMIT` picks ten.
- **References:** DuckDB's `GroupedAggregateHashTable` packs any key tuple into a row layout,
  compares a 16-bit salt before the key, and has a perfect-hash aggregate for small integer
  domains (`duckdb/src/execution/aggregate_hashtable.cpp`,
  `operator/aggregate/physical_perfecthash_aggregate.cpp`). ClickHouse picks a hash table per
  key shape: one fixed-width key, several fixed-width keys packed into a 64-, 128- or 256-bit
  integer, one string, serialised keys (`clickhouse/src/Interpreters/AggregatedDataVariants.h`).
  Both keep a top-N as a heap (`duckdb/src/common/sort/topn_heap.cpp`,
  `PartialSortingTransform`).
- **In RizzDB:** a hash table keyed by the packed fixed-width key tuple (integers, booleans,
  dictionary codes after gap 2), a serialised key otherwise; every aggregate function over
  every numeric type in the typed kernel; no ordering of the groups unless the statement asks
  for it, and a heap for `ORDER BY ... LIMIT` over the groups (ISS-0050). Expected: two keys
  249 ms → 20–40 ms; many groups about 2 times.
- **Issues:** ISS-0090 (keys and functions), with ISS-0084 (many groups) and ISS-0050 (top-N),
  both filed before.

### 6. `IN (...)` on a key scans the table

- **Measured** (ms): ten rows by a list of primary keys: 20.8 column-primary and 2254
  row-primary, against 0.06 (SQLite), 0.98 (DuckDB), 5.0 (ClickHouse); on Cloud Run 27.6 and 2697 against
  0.5, 1.0 and 7.3. The same ten rows by
  ten `id = k` statements take about 0.1 ms.
- **Why:** the parser turns `x IN (a, b, c)` into `x = a OR x = b OR x = c`; the planner
  has a point read only for one `pk = literal`, so the list becomes a full scan with a
  residual.
- **References:** SQLite iterates the list and seeks the index for each value
  (`sqlite/src/wherecode.c`, `codeINTerm`). ClickHouse turns the set into key ranges
  (`clickhouse/src/Storages/MergeTree/KeyCondition.cpp`). DuckDB pushes the list into the
  scan as a filter (`duckdb/src/optimizer/filter_combiner.cpp`, `TryPushdownInFilter`).
- **In RizzDB:** keep `IN` as a node of its own; on the primary key it is one batched point
  read (`get_many_by_pk_projected`, already there for joins), on the leading column of an
  ordered index a seek per value, elsewhere a pushed set predicate (a hash set, or a code set
  with gap 2). Expected: 20 ms → 0.05–0.2 ms. Common in applications ("the rows of this page
  of ids", ORMs' eager loading).
- **Issue:** ISS-0091.

### 7. `COUNT(DISTINCT x)` is not supported

- **Measured:** a parse error; the references answer in 1.7–10 ms.
- **References:** DuckDB keeps a hash table per distinct aggregate
  (`duckdb/src/execution/operator/aggregate/distinct_aggregate_data.cpp`); ClickHouse's
  `uniqExact` is a hash set per group (`AggregateFunctions/AggregateFunctionUniq.h`).
- **In RizzDB:** `DISTINCT` inside COUNT, SUM and AVG as a set per group (a bitmap over
  dictionary codes or a dense integer span, a hash set otherwise), charged to the query's
  memory.
- **Issue:** ISS-0092.

### 8. A full row by key from a column-primary table reads a chunk per column

- **Measured** (ms): 1.64 column-primary against 0.042 row-primary and 0.058 SQLite (DuckDB
  1.39, ClickHouse 6.4: the columnar engines share the cost). Three columns by key take
  0.010 ms.
- **Why:** each of the 16 columns' chunks is located, checked and decoded for one value; each
  repeat reads another key, so the decoded chunks are rarely reused.
- **In RizzDB:** this is the price of a column layout for `SELECT *` by key and the reason
  row-primary tables exist; it matters for the default (gap 1). Cheaper steps: decode one
  value of a chunk without unpacking the chunk (FOR and DICT allow it), and ISS-0082 (a
  projected read does not fetch the whole row).
- **Issue:** ISS-0093; ISS-0082.

### 9. The simplest scans are 3–6 times behind DuckDB

- **Measured** (column-primary / DuckDB / ClickHouse, ms): sum of one column 6.2 / 2.2 / 7.2;
  of three columns 24 / 4.8 / 17; top 10 by a column 15 / 3.0 / 9.4; join to 1000 rows 31 /
  8.1 / 30; join to 100k rows 97 / 28 / 69. RizzDB is level with ClickHouse and behind
  DuckDB.
- **Why (to confirm by a profile):** batches of 1024 rows built as `ColumnVec` with a
  `Vec<bool>` validity, float aggregates outside the typed kernel, a top-N that materialises
  rows, a join that gathers whole batches per probe.
- **References:** DuckDB scans FOR/bit-packed segments straight into flat vectors of 2048
  rows and aggregates with tight loops per type; its joins on a dense integer key use a
  perfect hash (`duckdb/src/execution/perfect_hash_join_table.cpp`).
- **In RizzDB:** a profile per query first (the query profile, ISS-0041, then `perf`);
  ISS-0016 already holds packed validity and encoded filters. Expected: 2 times, not 10.
- **Issue:** ISS-0094 (profile and the float kernels); ISS-0016.

### 10. Size on disk and load time

- **Measured:** 255 MiB column-primary and 396 MiB row-primary against 196 (DuckDB), 153
  (SQLite), 124 (ClickHouse); the load takes 20–25 s against 1.5–6 s. The load goes through
  SQL inserts in transactions of 5000 rows, as an application would write, and three
  secondary indexes; the references load a file in bulk.
- **In RizzDB:** part of the write comparison (ISS-0095): a bulk load path, and which chunk
  compression (ClickHouse and DuckDB compress text with LZ4/ZSTD and FSST).

### 11. Writes: a predicate's UPDATE and DELETE scan every row into memory; no bulk load

- **Measured (2026-12-05, ISS-0095):** an UPDATE or DELETE of 1 % of 1M rows by a predicate
  on an unindexed column takes 2.1 to 2.9 s (DuckDB 14 and 79 ms, SQLite 0.2 and 0.4 s,
  ClickHouse 0.5 to 0.8 s) and 700 MiB; the load of the three tables takes 16 s (row) and
  25 s (column) against 1.3 (ClickHouse), 3.4 (DuckDB) and 6.2 s (SQLite).
- **In RizzDB:** `exec_update` and `exec_delete` call `Txn::scan`, which returns every row
  of the table as a `Row`, and evaluate the filter row by row; neither the columnar scan,
  the pushed predicates nor an index is used. The load is SQL text parsed and executed a
  statement of 5000 rows at a time, each row through the transaction's write set, the
  log, the memtable and three indexes.
- **The references:** find the rows with the same scan as a SELECT (DuckDB: a vectorized
  scan giving row ids, then an in-place update of the column segments; SQLite: the
  query planner's loop with a one-pass update); load in bulk by building sorted files or
  segments directly (ClickHouse: a part per block of rows, no log; DuckDB: appends of
  column segments, the index built after).
- **Where RizzDB already leads:** a statement of 1000 or 5000 rows (7 and 39 ms; DuckDB
  132 and 747, SQLite 66 and 134; only ClickHouse's unsynced insert is faster), and
  reads beside writes: a point read keeps its 0.02 ms (p99 0.05) with 195 writes a second
  beside it, and the column-primary scans their 3 to 5 ms; DuckDB's point read takes
  0.8 ms, ClickHouse's 10 ms and its updates stop its scans.
- **Issues:** ISS-0122 (the predicate's rows through the query engine, bounded memory;
  done, see "Changes since the first results"), ISS-0125 (one read a row), ISS-0123 (a
  bulk load), ISS-0124 (the commits on a real disk).

### What RizzDB already does as well as the best

- Serving reads through an index on one vCPU: a row or three columns by key in 0.01–0.04 ms,
  an indexed equality or range with a limit in 0.04–0.2 ms, a filter with an ordered top 24
  in 0.1–0.17 ms, a row joined to its dimension in 0.03–0.09 ms. That is SQLite's class and
  10–100 times DuckDB and ClickHouse, which answer each in 1–25 ms.
- The first query of a fresh process: an aggregate over 1M rows in 116 ms on a
  column-primary table on Cloud Run, the fastest of the five (DuckDB 160 ms).
- Memory: a column-primary scan workload peaks at 42 MiB, the least after SQLite.

## Changes since the first results

Dated notes; the tables above are the first run's and are not edited.

- **2026-12-04, ISS-0091 (gap 6):** `IN` on a one-column primary key is point lookups. Ten
  rows by key list, the session, ms: 2254 → 0.28 (row-primary), 20.8 → 0.33
  (column-primary); SQLite 0.035, DuckDB 0.90. Left: lists past 4096 keys or on a column
  without an index (ISS-0096), a list on an ordered index (ISS-0097), the cost of an
  uncached point read (ISS-0098). Found on the way and fixed: statements with tens of
  thousands of `IN` values or chained operators overflowed the stack.
- **2026-12-04, ISS-0087 (gap 2):** a Text slot stored as a dictionary is scanned as codes.
  The session, column-primary, ms: text equality with a sum 162 → 27 (DuckDB 6.4),
  `GROUP BY` 5 texts 148 → 27 (6.4), 1000 texts 284 → 183 (6.6). Left: the aggregate's group
  lookup by string and a kernel for text keys (ISS-0090).
- **2026-12-04, ISS-0088 (gap 3):** a columnar scan takes one range per column and the
  executor does not test them again. The session, column-primary, ms: two predicates
  34 → 19 (DuckDB 4.0), a Bool filter 31 → 13, filter 50 % 18 → 15 (2.7), text equality
  27 → 18 (8.5). Left: the cost of each test (ISS-0094).
- **2026-12-04, ISS-0090 (gap 5):** rows are assigned to groups column by column, through
  a hash index, and by dictionary code. The session, column-primary, ms: `GROUP BY` two
  keys 109 → 37 (DuckDB 15), 1000 texts 178 → 57–70 (6.7). Left: a dictionary's per-group
  cost in the scan (ISS-0099), a typed fold for a text key (ISS-0094).
- **2026-12-04, ISS-0089 (gap 4):** a `LIKE` pattern is compiled once and tested on a text
  column's strings in place (a dictionary's once per entry used). The session,
  column-primary, ms: `LIKE` on a long text 327 → 126 (DuckDB 35). Left: the scan builds
  every string before the test (ISS-0100).
- **2026-12-05, ISS-0092:** `COUNT`, `SUM` and `AVG` take `DISTINCT`. The session,
  column-primary, ms: `COUNT(DISTINCT)` of 1000 integers in 1M rows 11.1 (DuckDB 3.9;
  before: a parse error). Left: a dense set for few values (ISS-0101).
- **2026-12-05, ISS-0086 (gap 1):** a row-primary table's full scan goes through the
  columnar cursor over stored rows (only the read columns decoded, ranges pushed), and a
  stream's first batches are small. The session, row-primary, ms: every scan statement
  2 500–3 300 → 540–1 010 (sum of one column 539; SQLite 30, DuckDB 1.5); a filtered
  `LIMIT 10` 6.2 → 1.9 (column-primary 13 → 0.5). Left: the load and walk of every block
  per scan (ISS-0102), the cost model's constants (ISS-0103).
- **2026-12-05, ISS-0099:** a chunk of dictionary codes ends at its row group's end (a
  fifth of the rows had been added string by string after each group's end). The session,
  column-primary, ms: `GROUP BY` 1000 texts 77–87 → 36 (DuckDB 6.5), 5 texts 24 → 13
  (6.5), two keys 58 → 48 (11.7). Left: the dictionary built per group and scan, the
  typed fold for a text key (ISS-0094).
- **2026-12-05, ISS-0094:** integer columns are unpacked 64 values at a time by a routine
  of their width, aggregates without GROUP BY read the column in place, a top-K rejects rows
  by one integer comparison, a join by a unique integer key probes a dense array. The
  session (noisy), column-primary, ms: sum of three columns 30 → 16 (DuckDB 3.6), filter
  50 % 20 → 11 (3.2), top 10 by a column 17 → 9.5 (3.6), join to 1000 rows 31 → 15 (8.5),
  to 100k rows 76 → 41 (26). DuckDB with one thread equals DuckDB with four here: the gap
  left is per row, not parallelism. Left: the chunk read and check per scan (ISS-0104),
  other joins (ISS-0105), grouped `MIN` / `MAX` and float sums (ISS-0106).
- **2026-12-05, ISS-0102 (gap 1):** a row-primary scan resolves a block's rows in one run
  straight into columns, reads its blocks ahead in spans (50 000 file reads a scan → 500)
  and walks a row's common values in place. The session (noisy), row-primary, ms: sum of
  one column 590 → 336 (SQLite 32), `COUNT(*)` 613 → 318, GROUP BY 10 integers 651 → 362
  (58), join to 1000 rows 702 → 378 (SQLite 1611). Left: the checksum, the walk and the
  cache's turnover per block (ISS-0107, with ISS-0047).
- **2026-12-05, ISS-0096:** a list of values (`IN`, `NOT IN`, an `OR` of equalities on one
  column) is one membership test per row, its range goes to the columnar scan, and a key
  list past 4096 keys is read by key while that costs less than the scan by the table's
  size. The session (noisy), 1M rows, `COUNT(*)`, ms, column-primary / row-primary (DuckDB
  with one thread, SQLite): `id IN` 5000: 5900 → 13 / 27 (57, 8); `id IN` 200 000:
  239 000 → 354 / 706 (2260, 370); `amount IN` 20 000: 39 / 410 (161, 138);
  `amount NOT IN` 20 000: 38 / 397 (11 539, 190). Left: the cost of a very long list before
  the scan (ISS-0108).
- **2026-12-05, ISS-0109:** a `GROUP BY` outside the integer kernel finds a row's group by
  the row's stored values (no key of values per group of a batch), keeps the keys as typed
  columns and selects the top groups without sorting all. The session (noisy), 1M rows,
  column-primary, ms (DuckDB with one thread): join and `GROUP BY` text and integer into
  100k groups 549 → 317 (40); two integers into 1M groups 1085 → 417 (66); text and integer
  into 10k groups 229 → 125 (21); 100k integers, top 10: 94 → 56 (25). Left: one probe of
  the group table per row (ISS-0084); text keys of a row-primary table (ISS-0110).
- **2026-12-05, ISS-0047:** a scan of a row-primary table leaves its blocks in the block
  cache only when the table's runs take at most a quarter of the cache. The session
  (noisy), row-primary, 1M rows, ms: `COUNT(*)` 305 → 190, sum of one column 335 → 230
  (SQLite 32), GROUP BY 10 integers 400 → 250; peak memory 190 MB → 49 MB; a 100k-row
  table's scan stays cached (5.5). Left: the checksum, the walk and the copy per block
  (ISS-0107).
- ISS-0111 (2026-12-05): deep row groups close at 2 MiB (512 KiB before), a group takes
  the last group's dictionary when the bytes are the same, dictionary codes are decoded a
  block at a time. Column-primary, 1M rows, ms: `GROUP BY` 1 000 texts 32.6 → 9.1 (DuckDB
  4.5), text and integer keys 109 → 83, the other scans 5 to 15 % faster, point reads the
  same. Found: a key range of a column-primary table reads row by row (ISS-0112).
- ISS-0112 (2026-12-05): a key range of a column-primary table is read as columns (the
  typed fetch by row ids). Column-primary, ms: `COUNT(*)` over 10 000 keys 20.0 → 0.9
  (DuckDB 0.68, SQLite 0.25), 2 000 rows with a text column 4.2 → 0.7 (DuckDB 1.5). Left:
  the row-primary range, two tree reads a row (ISS-0113: 2.2 ms).
- ISS-0084 (2026-12-05): the groups of an aggregation in an open-addressing table of half
  hashes, one lookup a row for batches of many groups, a dictionary code's text hashed
  once, the group key's hash folded (texts that differ in their last bytes shared tags).
  Column-primary, ms (DuckDB with one thread): join and `GROUP BY` text and integer into
  100k groups 302 → 91 (41); two integers into 1M groups 370 → 193 (64); text and integer
  into 10k groups 79 → 36 (19); 100k integers, first 10: 56 → 48 (25). Left: ISS-0114.
- ISS-0104 (2026-12-05): a columnar scan whose columns take at most a quarter of the block
  cache leaves its chunks there (before, every scan read and checked every chunk again).
  Column-primary, ms: sum of three columns 12.1 → 9.4 (DuckDB 3.6), `GROUP BY` 5 texts
  13.0 → 8.9, 1000 texts 9.2 → 6.5 (4.5), filter 10 % 6.4 → 5.2, first 10 by a column
  8.9 → 7.2. Left: the decode and the per-slice lists (ISS-0116).
- ISS-0117 (2026-12-05): a fully checked chunk decodes without a second test a block, a
  filter's selection is built without a branch a row, the extreme of a whole batch runs in
  four lanes, a full top-k drops a batch's rows beyond its bound in one pass.
  Column-primary, ms: two predicates 13.3 → 6.6, sum of three columns 9.2 → 5.8 (DuckDB
  3.6), sum of one 3.1 → 2.3, filter 10 % 5.1 → 3.9, 50 % 8.3 → 6.4, `GROUP BY` 10
  integers 5.6 → 4.2, first 10 by a column 7.0 → 4.9.
- ISS-0116 (2026-12-05): a bulk slice's candidates are a run, not two lists of a number a
  row. Column-primary, ms: sum of one column 2.3 → 2.0, filter 10 % 3.9 → 3.5, `GROUP BY`
  10 integers 4.2 → 3.7, 5 texts 9.0 → 8.0, 1000 texts 7.2 → 6.4.
- ISS-0114 (2026-12-05): the statement with about 630k groups profiled. A quarter of its
  time is memory taken from the system again by every statement (glibc returns large
  blocks): 165 to 176 ms, 118 to 125 with mimalloc as the binary's allocator, for 45 to 60
  MiB more resident memory (ISS-0118, a decision of the user). The rest needs another
  layout of the groups (ISS-0119).
- ISS-0050 (2026-12-05): a select that only passes its one CTE or derived table through
  (columns, order, limit) runs as the inner query with that order and limit. The first 10
  of 100k groups through a CTE: 60 → 46 ms, the direct statement's time.
- ISS-0120 (2026-12-05): the run files' CRC-32C by carry-less multiplication (40 to 65
  GB/s instead of 13 to 17). Every scan of the row-primary table loses about 40 ms
  (`SUM(amount)` 217 → 178 ms); column-primary and cached reads are unchanged.
- ISS-0095 (2026-12-05): the comparison has a write and a mixed class ("Writes and a
  mixed load" above; gap 11).
- ISS-0122 (2026-12-06): an UPDATE or DELETE by a predicate finds its rows as a SELECT
  does and reads its own writes by key in one lookup. 1 % of 1M rows: UPDATE 2105 → 348 ms
  (row) and 2723 → 126 ms (column), DELETE 2291 → 488 and 2949 → 286 ms; the write class's
  peak memory 703 → 200 MiB. DuckDB 13 and 77 ms, SQLite 214 and 412 (ISS-0125 for the rest).
- ISS-0128 (2026-12-06): ordered index builds read only the indexed columns from column-primary
  tables instead of materializing whole rows.
- ISS-0093 (2026-12-06): point reads on column-primary tables validate and decode a single
  entry in place instead of unpacking the whole 2 MiB chunk. Bench VM, column-primary: full
  16-column row by primary key 5.10 → 1.48 ms.
- ISS-0082 (2026-12-06): projected primary-key point reads skip filling the full-row `RowCache`
  on column-primary tables.
- ISS-0100 (2026-12-06): `LIKE` / `NOT LIKE` pushed directly onto `PLAIN` and `DICT` text
  chunks without allocating per-row `Arc<str>` strings. Bench VM, column-primary: `LIKE` on
  a long text 131 → 8.04 ms (4.4x faster than DuckDB's 35.36 ms).
- ISS-0101 (2026-12-06): dense per-group bitset for `DISTINCT` aggregates plus dictionary
  reuse across row groups. Bench VM, column-primary: `COUNT(DISTINCT)` 8.26 → 3.37 ms (1.6x
  faster than DuckDB's 5.33 ms).
- ISS-0125 (2026-12-06): one-pass filtered row scan and batched `RowId` predicate
  `UPDATE`/`DELETE` with WAL `Patch` records. Bench VM (NVMe): 1 % UPDATE 109 → 58.5 ms
  (column), 314 → 296 ms (row); 1 % DELETE 221 → 82.3 ms (column, 1.2x of DuckDB),
  418 → 328 ms (row); peak memory 178–198 → 133–135 MiB.
- ISS-0123 (2026-12-06): `Database::bulk_load` streams validated rows directly into deep-level
  sorted `Rows` and `Keys` runs installed atomically through the manifest with WAL segment
  rollover. Bench VM (NVMe / PD): bulk load of the three tables + 3 indexes 14.59 → 4.85 s
  (row) and 20.29 → 6.62 s (column), faster than SQLite (6.90 / 7.52 s).
- ISS-0129 (2026-12-06): widened `compare.py` `mixed` key pool from 32 to 2048 and fixed
  `sqlbench` budget overrun loop exit; RizzDB leads all five engines on mixed point reads
  (0.017 ms vs SQLite's 0.025 ms) and analytical scans beside 197 writes/s.
- ISS-0107 & ISS-0110 (2026-12-06): zero-copy reusable `RowBlockScratch` decoding for uncached
  row-block scans, zero-allocation walked row filters, `EntriesSource::last_seq_complete` peek,
  and bounded shared O(1) `Dict` lookup on row-store text scans. Bench VM (NVMe), row-primary:
  `sum of one column` 174 → 119 ms, `sum of three` 197 → 129 ms, `filter 0.01–50 %` 200–221 →
  121–146 ms, `text equality` 296 → 158 ms, `LIKE` 288 → 166 ms, `group by 5 texts` 344 →
  175 ms, `group by 1000 texts` 334 → 183 ms, mixed analytical scans 170–187 → 118–122 ms.
- ISS-0119 (2026-12-06): single-cache-line open-addressing `SparseGroups`, direct
  `finish_sparse_columns`, and wide-jump `Kernel::fold` pre-check. Bench VM (NVMe):
  `group by 100k integers, top 10` 42.99 → 21.02 ms (column, beating DuckDB's 21.29 ms) and
  261 → 147 ms (row).
- ISS-0106 (2026-12-06): whole-batch typed `accumulate_whole` (`Int64`/`Float64`), branchless
  `Extremes::accumulate_whole`, and zero-allocation `fold_whole_grouped` with dense 1-key and
  2-key (`(I64, Dict)`, `(Dict, I64)`, `(I64, I64)`) caches. Bench VM (NVMe):
  `group by two keys` 27.51 → 8.90 ms (column, 1.5x faster than DuckDB's 13.35 ms) and
  376 → 178 ms (row).
- ISS-0098 (2026-12-06): compact zero-copy `RawKeys`/`LazyEntries` entries blocks (>2x smaller
  cache charge per block), batched `TableReader::key_owners` + `Txn::get_many_by_pk_batch` +
  `will_need_block` read-ahead hints, read-only zero-copy `Txn::get_many_columns`, and direct
  columnar projection for format-1 runs via `Block::append_columns`. Bench VM (NVMe): row-primary
  `indexed equality, aggregate` 25+ → 4.52 ms (>5x faster), `indexed range, limit 50` 0.13 →
  0.095 ms, `rizzdb-row` peak memory 134 → 115 MiB.
- ISS-0126 (2026-12-06): added 2, 8, and 32 concurrent-writer single-row commit benchmarks to
  `compare.py` and `rizzdb-sqlbench`. Bench VM: with 32 writers, RizzDB's WAL group commit
  sustains 44,765 rows/s (p99 2.32 ms) on NVMe and 37,362 rows/s (p99 1.85 ms) on `pd-balanced`
  — 14.5x–28.7x higher throughput and 39x–140x lower p99 than SQLite (3,088/s at 90.5 ms NVMe;
  1,303/s at 259 ms PD).

## Order of work proposed

1. ISS-0091 (`IN` on a key): small, removes a 300-times gap in a common serving statement.
2. ISS-0087 (dictionary codes), then ISS-0088 (multi-column pushdown) and ISS-0090 (hash
   aggregate keys): the three together are the analytic gap of 10–35 times; each builds on
   the previous one's selection and code vectors.
3. ISS-0089 (`LIKE`) and ISS-0092 (`COUNT(DISTINCT)`): independent, small.
4. ISS-0086 (row scan) once the default storage is decided: if tables become column-primary
   by default, the row scan matters less.
5. ISS-0094, ISS-0016 (kernels, parallel execution): the remaining 2–5 times against DuckDB.
