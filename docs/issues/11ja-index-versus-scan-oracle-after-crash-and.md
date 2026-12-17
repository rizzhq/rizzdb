---
id: ISS-11ja
title: "Index-versus-scan oracle after crash and recovery"
status: done
priority: P1
milestone: MS-0040
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-11ja — Index-versus-scan oracle after crash and recovery

## Goal

Extend the crash simulation so that after every simulated crash and recovery each bitmap, JSON path, full-text and ordered index returns exactly what a full table scan returns at the same snapshot.

## Behavior

1. **Shared index-versus-scan oracle (`rizzdb_txn::testing::index_oracle`):**
   - `check_txn_indexes_vs_scan(tx, seed)` inspects every live table visible at `tx`'s snapshot,
     runs a single full `tx.scan(table)`, and compares every live index on that table against pure
     full-scan evaluation over the scanned rows at the exact same snapshot:
     - **Ordered (`IndexKind::Ordered`)**: for every readable index, verifies full `index_entries`
       order and contents (including composite keys, `DESC`, `NULL` ordering, and uniqueness),
       reverse scans (`index_entries_rev`), prefix seeks, bounded ranges, and `LIMIT`.
     - **Bitmap / facet (`IndexKind::Bitmap`)**: verifies single-column `index_lookup` (present
       values, `NULL`, absent sentinel), `facet_counts`, multi-position/banded
       `facet_counts_filtered` (unfiltered, filtered, disjunctive selections, `rows`/`rows_not`
       masks), and `facet_candidate_ids`.
     - **JSON path (`IndexKind::JsonBitmap`)**: extracts observed `(dot_path, scalar)` pairs from
       scanned rows and verifies `json_bitmap_eval` (empty predicates, single/multi-value `Values`,
       absent path/value, numeric `Range` bounds, conjunctions) and `json_bitmap_facet_counts`
       (unfiltered, range-filtered, disjunctive selections, `base`/`base_not` masks).
     - **Full-text (`IndexKind::FullText`)**: builds an independent in-memory reference `FtsIndex`
       directly from the scanned rows and verifies `fts_search` and `fts_rank_scored` across
       single terms, multi-term conjunctions, exact `"phrase"` queries, absent/typo-1 queries,
       `within` candidate masks, and tight top-K limits (`total_hits`, exact `matched` `RowId`
       set, `used_typo_fallback`, and BM25 ranking/scores).
   - `check_engine_indexes_vs_scan(engine, seed)` waits for bitmap indexes to cover `visible_ts`
     and runs `check_txn_indexes_vs_scan` on a fresh read-only snapshot.
2. **Crash simulation and campaign integration (`crates/rizzdb-bench/src/crash.rs`):**
   - `crash_loop_inner` (used by `rizzdb-experiment crash` and `scripts/crash-campaign.py`) adds
     a full-text index (`items_fts`) and a JSON path bitmap index (`items_jbm`) on `items`, and
     mutates `items.payload` across inserts, updates, patches, and `NULL` transitions.
   - Every recovery in `crash_loop_inner`, `check_backup_restore`, and `multi_writer_crash_loop`
     runs `check_engine_indexes_vs_scan` across all four index families and records checked counts
     in `CrashStats` / `MultiWriterCrashStats`.

## Tests

- Fast push-CI test (`crates/rizzdb-txn/tests/fast/index_oracle.rs`): exercises all four index
  families across `Reference`, `Lsm`, and `Column` storage after simulated crashes, on pinned
  older MVCC snapshots with dirty rows, and inside read-write transactions with uncommitted writes.
- Slow crash-loop tests (`crates/rizzdb-bench/tests/slow/crash_loop.rs`): assert all four index
  families are checked on every recovery in single-driver, async, backup, and multi-writer crash
  loops.
- Crash campaign smoke run (`CRASH_CAMPAIGN_SEEDS=2 scripts/crash-campaign.py`) verifying the
  extended `rizzdb-experiment crash` binary across `reference`, `lsm`, and `column` with `0%` and
  `50%` async commits.

## Outcome

Delivered as specified:

- Added the shared index-versus-scan oracle in `crates/rizzdb-txn/src/testing/index_oracle.rs`
  (`check_engine_indexes_vs_scan`, `check_txn_indexes_vs_scan`, `IndexOracleStats`), comparing
  every live ordered, bitmap/facet (plain and banded), JSON path bitmap, and full-text index
  against a full `Txn::scan` at the same MVCC snapshot (including dirty rows and uncommitted own
  writes).
- Extended `crates/rizzdb-bench/src/crash.rs` (`crash_loop_inner`, `check_backup_restore`, and
  `multi_writer_crash_loop`) to maintain `items_fts` and `items_jbm` alongside the existing
  bitmap and ordered indexes, mutate `items.payload` across updates/patches/`NULL` transitions,
  and run `check_engine_indexes_vs_scan` after every simulated crash recovery and backup restore.
- Added the fast push-CI test `crates/rizzdb-txn/tests/fast/index_oracle.rs` covering all four
  index families across `Reference`, `Lsm`, and `Column` storage after crash recovery, on pinned
  older MVCC snapshots with dirty rows, and inside read-write transactions with uncommitted writes.

Verification:
- `cargo nextest run -p rizzdb-txn --test fast index_oracle --profile ci`: 1 passed (`0.30 s`).
- `CRASH_CAMPAIGN_SEEDS=2 scripts/crash-campaign.py`: 12/12 passed (`reference`, `lsm`, `column`
  × `0%`/`50%` async, backups on; e.g. `lsm` seed 1 checked `6` tables, `4` ordered, `6` bitmap,
  `2` JSON bitmap, `2` full-text indexes, `120` oracle queries in `1.34 s`).
- `cargo nextest run -p rizzdb-bench --test slow --cargo-profile release-checked`:
  `crash_loop_recovers_every_time_with_lsm`, `crash_loop_recovers_every_time_with_column_tables`,
  `crash_loop_with_backup_stream`, and `multi_writer_crash_loop_recovers_every_time` all passed.
- Local pre-push gate (`scripts/check-closeout.py --pre-push`) passed prior to push.


