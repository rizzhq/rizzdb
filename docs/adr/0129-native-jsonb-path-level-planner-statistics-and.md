# ADR-0129 — Native JSONB path-level planner statistics and ANALYZE

- **Status:** accepted
- **Created:** 2026-12-30
- **Amends:** [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Related:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0086](0086-explain-text-of-the-new-engine-s-plans.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)

## Context

`JSONB` columns carry heterogeneous semi-structured keys whose selectivity varies by orders of
magnitude across paths (e.g., an ultra-selective `doc->>'event' = 'purchase'` vs. a ubiquitous
`doc->>'env' = 'prod'`). Without path-level statistics, RizzDB's planner (`Leaf::rows`,
`JoinPlan::order`, and `access/choose.rs`) falls back to a fixed `0.1` selectivity per conjunct and
full-table row counts for join-key distinctness, causing suboptimal multi-table join orders and
mispriced ordered-index stop scans on skewed `JSONB` workloads. At the same time, naively treating
untracked paths as `~0` selectivity creates catastrophic underestimation bugs (picking nested-loop
or wrong build sides on keys that were simply truncated by the statistics cap).

## Decision

1. **Compact path-level summary (`rizzdb_core::json::JsonbPathStats`):**
   - Each analyzed `(TableId, ColumnId)` stores a bounded `JsonbPathStats` summary: header counts
     (`analyzed_rows`, `nonnull_rows`, `total_rows`), `untracked_frac` (upper bound on fraction of
     rows that can hold any untracked path), `complete` (`FLAG_COMPLETE`, true only when every
     visible row was scanned without dropping or truncating any path), and a sorted table of
     per-path records keyed by segment vector (`Vec<String>`).
   - Each `JsonbPathRecord` stores `present`, `json_null`, `array`, `string` counts, `ndistinct`,
     top-K MCVs (canonical text, optional numeric `f64`, frequency), and equi-depth numeric or text
     histogram bounds. Collection is bounded in rows, paths, depth, key/value lengths, and per-path
     samples, and metered against the statement's `QueryMemoryPool`.
2. **Engine-level lifecycle & `Storage` seam:**
   - `ANALYZE [VERBOSE] [table [(col, ...)]]` scans visible rows of the target `JSONB` column(s)
     under a read-only snapshot, builds `JsonbPathStats`, and installs `Arc<JsonbPathStats>` into
     `EngineInner`'s leaf-ranked statistics map keyed by `(TableId, ColumnId)`.
   - Entries are invalidated on `DROP TABLE` / reaping and `ALTER TABLE` column changes; `TRUNCATE`
     naturally starts clean via its fresh `TableId`. `Storage::jsonb_path_stats(TableId, ColumnId)`
     exposes read-only access to the planner.
3. **Conservative selectivity invariants:**
   - Distinguish `->` / `#>` (`present`) from `->>` / `#>>` (`present - json_null`), and unwrap
     typed casts such as `(doc->>'price')::numeric` onto the terminal-text path record.
   - Bail out (`None`, falling back to default heuristics) when a path contains an integer-like
     segment over any prefix with `array > 0`, or when `?` / `?|` / `?&` targets a prefix with
     `array > 0 || string > 0`.
   - Never estimate `~0` for an untracked path when `!complete`: bound untracked path presence by
     `untracked_frac`.
   - Consume path selectivity in `Leaf::rows`, path `ndistinct` in `JoinPlan::order`, and residual
     JSONB selectivity in `access/choose.rs` (`stop_entries`).

## Alternatives considered

- **Persisting stats in WAL/catalog tables immediately:** Adds on-disk format and crash-recovery
  surface ahead of full column-statistics persistence; keeping `JsonbPathStats` in an engine-owned
  in-memory store refreshed by `ANALYZE` delivers full planner value immediately and can later be
  serialized unchanged into a persistent stats catalog if needed.
- **Estimating untracked paths as `0`:** Triggers catastrophic join-order and nested-loop
  underestimates on high-cardinality JSONB schemas where rare or late-arriving keys miss the cap.

## Consequences

- Multi-table `JSONB` joins and filtered `ORDER BY ... LIMIT` queries pick optimal join orders and
  access paths after `ANALYZE`, while remaining immune to `~0` underestimates on truncated schemas.
- Stats are volatile across server restarts until re-run via `ANALYZE`, matching explicit
  `ANALYZE`-driven refresh semantics.
