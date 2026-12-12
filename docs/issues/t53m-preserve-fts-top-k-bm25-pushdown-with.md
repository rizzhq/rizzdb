---
id: ISS-t53m
title: "Preserve FTS Top-K BM25 pushdown with deterministic tie-breaker ORDER BY bm25() DESC, id ASC"
status: done
priority: P1
milestone: MS-0022
depends: []
created: 2026-12-11
closed: 2026-12-12
---

# ISS-t53m — Preserve FTS Top-K BM25 pushdown with deterministic tie-breaker ORDER BY bm25() DESC, id ASC

## Goal

In the PostgreSQL + extensions evaluation (`ISS-pntd`, [pg-extensions-eval.md](../experiments/pg-extensions-eval.md)),
broad single-term BM25 search with a standard deterministic tie-breaker
(`SELECT id, name, bm25() AS score FROM products WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 20`)
took `9.47 ms` p50 vs. ParadeDB's `1.21 ms` because `crates/rizzdb-query/src/sql/fts_pushdown.rs`
requires `select.order_by.len() == 1` to activate Block-Max WAND Top-K pushdown, falling back to
materializing and sorting all matching rows whenever a secondary tie-breaker column (`id ASC`) is
present.

Extend Top-K BM25 pushdown to accept trailing tie-breaker keys (starting with primary key `id ASC`,
matching Block-Max WAND's deterministic tie-breaking or fetching a bounded tie group) with parity
tests against full-scan sorting.

## Behavior

- **Tie-inclusive Block-Max WAND Top-K (`rizzdb-index` & `rizzdb-txn`):**
  - Add `FtsIndex::search_top_k_with_ties` / `search_top_k_with_ties_overlay` (backed by
    `TopKCollector` in `crates/rizzdb-index/src/fts/wand.rs`) and `Txn::fts_rank_scored_with_ties`
    / `Reader::fts_rank_scored_with_ties`.
  - Given `limit = offset + k`, Block-Max WAND skips every 128-doc block and tier whose upper bound
    is strictly below the `limit`-th highest score `cutoff`, and collects every document with
    `score >= cutoff` (all `< limit` strictly-higher-scoring documents plus the exact boundary tie
    group at `score == cutoff`).
- **General FTS Top-K pushdown with trailing tie-breakers (`crates/rizzdb-query/src/sql/fts_pushdown.rs`):**
  - Relax `plan_fts_select`'s `top_k_bm25` guard from `select.order_by.len() == 1` to any non-empty
    `ORDER BY` whose leading item matches `bm25(...) DESC` (by expression, alias, or ordinal) and
    whose trailing tie-breakers contain no FTS expressions.
  - When `select.order_by.len() == 1`: keep the existing zero-tie direct Top-K path.
  - When `select.order_by.len() > 1`:
    1. Call `reader.fts_rank_scored_with_ties(..., ask)` (`ask = offset + limit`).
    2. Partition results into `strictly_above` (`score > cutoff`, `< ask` rows) and `tied_at_cutoff`
       (`score == cutoff`), needing `need = ask - strictly_above.len()` rows from `tied_at_cutoff`.
    3. For `tied_at_cutoff`, if `select.order_by[1..]` matches the table's Primary Key (`id ASC` /
       `id DESC` or uniform-direction composite PK) or an exact-direction ordered secondary index
       whose columns cover all trailing tie-breakers (or ends on a unique/PK column), walk
       `reader.key_entries_within` / `reader.index_entries_within_range` with a bounded probe so
       only the winning `need` rows are selected without fetching rejected tied rows from storage.
    4. Otherwise (arbitrary tie-breaker expressions, non-indexed columns, uncommitted own writes, or
       sparse walk hitting its bound), fetch only the tie-breaker columns referenced by
       `select.order_by[1..]` for `tied_at_cutoff`, partition top `need` via `select_nth_unstable_by`
       in O(N) (respecting `BudgetGuard` & `check_cancel`), and sort the winning rows.
    5. Sort `strictly_above` (at most `ask - 1` rows) by `(score DESC, tie_breakers...)`, append the
       winning `need` rows from `tied_at_cutoff`, slice `[offset..offset+limit]`, and fetch the full
       projected `needed_cols` ONLY for those final `<= limit` rows.
  - `EXPLAIN` reports `FtsTopKScan` for `ORDER BY bm25() DESC, <tie_breakers...> LIMIT L`.

## Tests

- Unit tests in `crates/rizzdb-index/src/fts/tests.rs`:
  - `wand_top_k_with_ties_matches_brute_force_cutoff`: proves `search_top_k_with_ties` (single-term,
    multi-term, prefix, typo, phrase, and overlay) returns the exact set `{ d : score(d) >= cutoff }`
    matching full-corpus brute-force scoring, including when hundreds of docs tie at `cutoff`.
- SQL integration tests in `crates/rizzdb-query/tests/fast/sql/fts.rs`:
  - Parity tests comparing Top-K pushdown against full-scan sorting (forced via `WHERE fts_match(...)
    AND id >= -1000000`) across:
    - `ORDER BY bm25() DESC, id ASC LIMIT K` and `ORDER BY bm25() DESC, id DESC LIMIT K` with
      out-of-order and negative primary keys (`id = 100` inserted before `id = -5`).
    - `ORDER BY score DESC, 1 ASC LIMIT K OFFSET O` (alias + ordinal + offset).
    - Non-PK tie-breakers (`ORDER BY bm25() DESC, price_cents ASC, id DESC LIMIT K`) both with and
      without an ordered secondary index, plus expressions (`LENGTH(name) DESC`) and `NULL` values.
    - Large tie groups (all 154 matching rows tied on exact BM25 score) and mixed strict + tied
      groups, plus uncommitted writes inside an active transaction.
    - `EXPLAIN` confirms `FtsIndexScan` with `ties=N` is chosen for `ORDER BY bm25() DESC, id ASC
      LIMIT 20` and multi-column tie-breakers.

## Outcome

- Added tie-inclusive exact Block-Max WAND collection (`TopKCollector`, `score_top_k_with_ties`,
  `search_top_k_with_ties`, `search_top_k_with_ties_overlay`, `Txn::fts_rank_scored_with_ties`,
  and `Reader::fts_rank_scored_with_ties`), skipping all blocks/tiers strictly below the `k`-th
  BM25 score while retaining every document tied at the cutoff.
- Relaxed SQL FTS Top-K pushdown (`crates/rizzdb-query/src/sql/fts_pushdown.rs`) to accept any
  non-FTS trailing `ORDER BY` tie-breakers after `bm25(...) DESC`, resolving boundary ties via
  primary-key (`key_entries_within`) or ordered-secondary-index (`index_entries_within_range`)
  walks when selective, or minimal-column fetching + `O(N)` `select_nth_unstable_by`, while
  fetching full projected columns only for the final `LIMIT` rows.
- Verified exact parity against full-scan sorting across in-memory, uncommitted-transaction,
  checkpointed, and reopened `.fts` v5 states (`wand_top_k_with_ties_matches_brute_force_cutoff`
  and `sql_fts_top_k_bm25_pushdown_with_tie_breakers_parity`) and passed `scripts/check-closeout.py
  --fast` (1473/1473 `nextest` CI tests).


