# Phase 67 — Per-Query Profile and `EXPLAIN ANALYZE` (ISS-0041)

- **Status:** Closed (2026-12-02; fast tier and full checks, local checks only)
- **Roadmap item:** ISS-0041
- **Goal:** A slow demo request in Cloud Trace showed one span per operation with its plan line
  and row count, so "why is this 4 s" needed a local reproduction. A query should say what it
  read and where its time went, in the trace, in SQL and in the demo.

## Behavior

- **`rizzdb_core::profile`** (re-exported as `rizzdb::profile`): `capture(f)` returns `f`'s
  result with a `QueryProfile` of what the calling thread did inside it. The read paths add to
  `Counter`s (`count`) and time `Phase`s (`timer`, `timed`); outside a capture both are a
  thread-local load and a branch. Captures nest (an outer one includes an inner one's).
- **Phases are exclusive:** a phase timed inside another (a file read inside a fetch) is taken
  out of the outer one, so a query's phases sum to at most its total; the rest is `(other)`.
  A timer wraps a call or a batch, never a row.

  | Phase | Covers |
  | --- | --- |
  | `plan` | parsing, binding, rewriting, planning (SQL, queries, facet queries) |
  | `scan` | a table scan's batches (the storage's merge and decode) |
  | `point_read` | reads by primary key |
  | `ordered_read` | ordered-index entries and the rows they fetch |
  | `set_build` | a row set from sorted entries (range facets) |
  | `bitmap_scan`, `facet_count`, `facet_candidates` | the engine's bitmap reads |
  | `fts_match` | a full-text match and its ranking |
  | `fetch` | rows by row id |
  | `filter_project`, `sort`, `aggregate`, `join_build`, `join_probe`, `materialize` | the operators |
  | `file_read` | run-file reads (inside any of the above) |

- **Counters:** block-cache hits and misses, file reads and bytes, point reads, ordered entries,
  rows fetched, scan rows / batches (and, for column scans, `ScanStats`' examined rows, chunks,
  decoded values, skipped groups), facet candidates and values, full-text matches, sort /
  aggregate / join rows, and the bytes charged to the query memory pool.
- **`EXPLAIN ANALYZE <select>`** runs the query and returns the plan of every plain select it
  ran (one per CTE, subquery or expression layer, in execution order), `Rows: n` and the profile
  (`Total`, the phases longest first with their calls, the non-zero counters). Unlike plain
  `EXPLAIN` it covers queries evaluated above the planner (expressions over aggregates, CTEs).
- **Demo:** every engine operation of a request is captured. The profile is in the response's
  `queries[].profile` (`phases`: `[name, ms, calls]`, `counters`); the engine log expands an
  operation to its phases and counters, the SQL playground shows a query's profile and prints
  `EXPLAIN [ANALYZE]` as text. Each operation's span carries `db.rizzdb.count.<counter>` and
  `db.rizzdb.phase_ms.<phase>`; an operation of 50 ms or more also gets a child span per phase
  of 1 ms or more (`rizzdb.phase.<name>`, laid out one after another from the operation's start:
  a phase's time is the sum of its calls, `db.rizzdb.phase.layout = aggregated`).

## Tests

- `profile::tests` (`rizzdb-core`): nothing recorded outside a capture, exclusive times that sum
  to at most the total, nesting, a timer that outlives its capture.
- `facade_and_server::query_profile_and_explain_analyze`: a point read, an ordered page, an
  aggregate over a join and a cold scan after a reopen each report their phases and exact
  counters; `EXPLAIN ANALYZE` extends `EXPLAIN`'s plan with the row count and the profile.
- `facade_and_server::explain_analyze_covers_expressions_and_ctes`.
- `otel::tests::a_slow_operation_gets_a_child_span_per_phase`,
  `builds_and_posts_valid_otlp_http_json_batch` (attributes).
- Demo assets: `node --check`, and a headless walkthrough at 1440 and 390 px (engine log
  profile by click and keyboard, search, playground `EXPLAIN ANALYZE` and query profile,
  analytics) with no console or page errors.

## Outcome

- Delivered as specified. A query reports its phases and counters through `rizzdb::profile`,
  `EXPLAIN ANALYZE`, the demo's response / engine log / playground, and its Cloud Trace span.
- First readings on the 1M-product demo database (local container, indicative; they open ISS-0040):
  - `FACET ROWS` for "headphones" ordered by price, 24 rows: 117 ms, `rows_fetched` 169,804 and
    `sort_rows` 169,780 — every candidate is fetched and sorted for one page.
  - A BM25 page for "wireless": 30 ms, 27,456 candidate rows fetched for the total.
  - A category with a price range: `ordered_read` 160–200 ms for 480,839 entries.
  - `GROUP BY product_id` top 10 over 125k order items: `aggregate` 154–180 ms, 37 MB.
  - A repeated scan reports the same block-cache misses and file reads as the first.
- **Not done:**
  - The cost of a capture was not measured (no benchmark runs with one; outside a capture the
    read paths pay a thread-local load and a branch per call or batch).
  - The engine's bitmap work is timed per call from the query layer (`facet_count`,
    `facet_candidates`, `bitmap_scan`, `fts_match`), not broken down inside `rizzdb-index`.
  - Phase spans show durations, not a timeline (a phase's calls are summed).
  - Writes (`INSERT`, `UPDATE`, commit) are not instrumented.
