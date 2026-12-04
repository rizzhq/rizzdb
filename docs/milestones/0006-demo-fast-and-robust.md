---
id: MS-0006
title: "The demo on Cloud Run is fast and robust"
status: done
created: 2026-12-03
closed: 2026-12-04
---

# MS-0006 — The demo on Cloud Run is fast and robust

## Goal

The deployed demo (`demo.rizzdb.com`: Cloud Run, 1 vCPU / 512 MiB, scale to zero, 1M products)
is where RizzDB is seen. A visitor usually meets a fresh instance: the cold start, the first
requests after it, and requests that run after others have filled the caches. Each issue of this
milestone removes one cost the query profile (ISS-0041) shows there; at the end every request a
visitor makes answers fast on a fresh instance as well as on a warm one, and the instance stays
within its memory under concurrent heavy queries.

## Exit criteria

**Approved by the user on 2026-12-03.** Changing a criterion is the user's decision (`AGENTS.md`). Baselines are the deployed revision `e237267` (ISS-0044)
unless noted; ISS-0052 measures all of them by the protocol below before other code changes.

| # | Criterion | Target | Baseline |
| --- | --- | --- | --- |
| E1 | Cold start: the database opens (process start to ready) | median ≤ 3 s over 10 starts, every start ≤ 6 s | 4–5 s; one start in 40 took 16.6 s |
| E2 | First request after a start: engine time of each storefront request and playground preset | ≤ 300 ms each | "Laptops by CPU/RAM" 435 ms; first sorted pages 126–132 ms |
| E3 | After other requests (caches shared with them): each playground preset | ≤ 1.3 × its warm time | "Laptops by CPU/RAM" 231 ms against 125–152 ms (≈ 1.7 ×) |
| E4 | Warm: storefront requests and playground presets | storefront ≤ 40 ms, presets ≤ 150 ms (medians) | sorted pages 25–34 ms; "Laptops by CPU/RAM" 125–152 ms; the rest measured by ISS-0052 |
| E5 | Load: 26 concurrent heavy playground queries | peak RSS ≤ 480 MiB, every query answers or fails with the query-memory error, no restart | ≈ 470 MiB peak (Phase 64, locally with tuned malloc) |

## Protocol

- **Where:** the deployed revision, measured through the public HTTP API; engine time is the
  query profile's total (`queries[].profile` of the response, the span on Cloud Trace).
- **Fresh instance:** a new revision or an instance started after scale to zero; one reading of
  each first request per start, three starts, the median.
- **After other requests:** a fixed sequence of the other storefront and analytics requests,
  then the preset; three readings, the median.
- **Warm:** the same request five times in a row, the median of the last five after one
  warm-up.
- **Cold start:** the engine's open time from the instance log, ten starts.
- **Load:** the playground's heavy presets, 26 at once, peak RSS from the instance's memory
  metric.
- The script that runs this protocol is ISS-0052; its results go into each issue's outcome.

## Scope

In: the engine paths the demo's requests use (reads, facets, aggregates, scans, the cache,
open), the demo's configuration, and the robustness caps a long-running instance needs
(ISS-0043, ISS-0051). Out: new demo features, the UI, other deployments.

The demo shows where costs are; it is not what the engine is tuned for. Every engine change of
this milestone helps the class of workloads that has the cost, not the demo's requests alone
([development process, "Measurements"](../development-process.md#measurements)): no special
case for the demo's schema, data or queries, no default tuned to its instance. The demo's own
settings change in its configuration. A criterion only reachable by a demo-specific change is
reported as missed at the close.

## Comparison with other engines

Added on 2026-12-04 at the user's request (ISS-0085): the exit criteria say whether the demo
is fast enough; this says where the engine stands against DuckDB, SQLite and ClickHouse and
how much room is left. It changes no criterion. Full tables, protocol and the analysis of
each gap: [experiments/engine-comparison.md](../experiments/engine-comparison.md).

Synthetic data (1M rows of 16 columns), the same statements on every engine, one thread,
Cloud Run job of 1 vCPU / 512 MiB (run `cmp-1372c4f-1`, 45 fresh instances, all rows equal
across engines). Medians in ms:

| query | RizzDB row-primary | RizzDB column-primary | DuckDB | SQLite | ClickHouse |
| --- | --- | --- | --- | --- | --- |
| sum of one column | 2503 | 9.2 | 1.9 | 78 | 18 |
| filter 1 % | 2846 | 8.6 | 4.3 | 27 | 28 |
| two predicates | 2860 | 50 | 4.9 | 147 | 19 |
| text equality | 3076 | 181 | 8.8 | 159 | 45 |
| `LIKE '%text%'` | 3619 | 377 | 63 | 193 | 2.4 |
| GROUP BY 10 integers | 3139 | 19 | 9.3 | 123 | 40 |
| GROUP BY 1000 texts | 3424 | 364 | 12 | 791 | 51 |
| GROUP BY two keys | 3474 | 257 | 28 | 4066 | 126 |
| join to 100k rows, GROUP BY | 3600 | 113 | 44 | 1988 | 128 |
| three columns by primary key | 0.019 | 0.012 | 0.58 | 0.031 | 4.1 |
| filter, top 24 by an indexed order | 0.29 | 0.13 | 10.8 | 0.13 | 48.5 |
| row joined to its dimension | 0.089 | 0.040 | 1.1 | 0.049 | 5.5 |
| ten rows by `IN` list of keys | 2697 | 27.6 | 1.0 | 0.49 | 7.3 |
| first query of an instance: aggregate | 2405 | 116 | 160 | 172 | 146 |
| peak memory (MiB) | 225 | 42 | 113 | 26 | 287 |

- **Serving reads** (a key, an index, a small join): RizzDB is in SQLite's class and 10–100
  times ahead of DuckDB and ClickHouse; on a fresh instance it needs about one block read
  per query (10–15 ms each on Cloud Run's file system, as for every engine).
- **Analytic scans, column-primary:** 2–6 times behind DuckDB on numeric columns, level with
  ClickHouse, far ahead of SQLite; the first aggregate of a fresh instance is the fastest of
  the five.
- **Large room:** text columns (15–35 times behind DuckDB: ISS-0087), several predicates
  (10 times: ISS-0088), grouping by more than one integer key (10 times: ISS-0090, ISS-0084,
  ISS-0050), `LIKE` (ISS-0089), `IN` on a key (a full scan: ISS-0091), `COUNT(DISTINCT)`
  (not supported: ISS-0092), and scans of row-primary tables, the default storage (300–1300
  times behind DuckDB, 20–40 times behind SQLite: ISS-0086, with the question of the default).
- The gap issues are filed under MS-0008 (measured against the references, the largest gaps
  closed); which of them are done before this milestone closes is the user's decision.
  Writes and a mixed load are not measured yet (ISS-0095).

## Outcome

Closed by the user on 2026-12-04: the exact targets matter less than where the engine stands
against the best products, which is MS-0008's subject from here.

Measured by the protocol on the deployed revision `5ee1137` (workflow run 47376224252; E1
again alone an hour later, run 47380298745):

| # | Target | Measured | Verdict |
| --- | --- | --- | --- |
| E1 | median ≤ 3 s over 10 starts, every start ≤ 6 s | median 1747 ms over 60 starts, 59 of them ≤ 6 s and one 6034 ms; the 10 starts of the second run: median 1977 ms, maximum 2932 ms | missed by one start of 60 (34 ms over); met in the run of 10 |
| E2 | first request ≤ 300 ms each | largest medians: analytics 293 ms, narrow range 256 ms, "Laptops by CPU/RAM" 237 ms | met (analytics with a thin margin) |
| E3 | preset after other requests ≤ 1.3 × warm | ratios 0.91–1.06 | met |
| E4 | warm: storefront ≤ 40 ms, presets ≤ 150 ms | storefront at most 38.7 ms (search by price descending); presets at most 72.9 ms | met |
| E5 | 26 concurrent heavy queries: peak RSS ≤ 480 MiB, no restart | peak RSS 320.9 MiB, 57 answered and 47 refused with the query-memory error, no restart | met |

No criterion was changed. E1's one slow start is reported as a miss, not explained away: the
open time on a fresh Cloud Run instance depends on the first reads of the image's files
(10–15 ms a block, see the comparison above).

**Done:** ISS-0045, ISS-0046, ISS-0048, ISS-0049, ISS-0052 to ISS-0068, ISS-0085.

**Moved:** ISS-0047 (streamed scan of a small row table), ISS-0050 (order and limit pushed
into a grouped aggregate) and ISS-0084 (GROUP BY over many groups) to MS-0008; ISS-0043
(format and memory caps), ISS-0051 (backpressure and durability polish) and ISS-0080 (a
test failing under tiny LSM settings) to MS-0009.
