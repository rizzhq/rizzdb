---
id: ISS-039y
title: "Fix nightly closeout findings: SWAR find_bytes borrow false positive, re-entrant gc CloseState gate, and release-mode timeout test"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-039y — Fix nightly closeout findings: SWAR find_bytes borrow false positive, re-entrant gc CloseState gate, and release-mode timeout test

## Goal

The `MS-0028` closeout `nightly.yml` run (`49136380005`) surfaced 3 failures across `differentials`,
`full`, `lsm-tiny`, and `storage-column`:

1. **P0 — SWAR `find_bytes` silent false positive (`crates/rizzdb-core/src/like.rs:607`):**
   - `has_zero_byte` borrows across an adjacent `0x00, 0x01` byte pair, setting bit 7 on the
     `0x01` lane as well. When `has_zero_byte(w1 ^ first_splat) & has_zero_byte(w2 ^ last_splat)`
     aligns that spurious bit with a real `last` match (e.g., needle `"40"` against `"lpha_4501"`,
     where `'4' ^ '4' = 0x00` and `'5' ^ '4' = 0x01`), `find_bytes` skipped verifying `haystack[at]`
     and `haystack[at + last_off]`, causing `LIKE '%_40%'` to falsely match `'alpha_4501'` (caught
     by `wide_table_sql_differential_past_rank_and_chunk_boundaries`, `seed=1367228566`).
2. **P0 — Re-entrant `EngineInner::gc()` invoking `reap_dropped_tables()` while holding `CloseState::gate` (`crates/rizzdb-txn/src/retention.rs:144`):**
   - `crash_loop::async_crash_loops_recover_a_prefix_on_{reference,lsm}_storage` calls `engine.gc()`
     inside a checkpoint interleaving hook while `CloseState::gate` is held, tripping
     `CloseState::assert_not_held()` (which guards against calling `TaskHandle::stop()` inside the
     close gate).
3. **Test flake under `release-checked` (`crates/rizzdb/tests/suite/facade_and_server.rs:1970`):**
   - `statement_timeout_and_metadata_truncate_through_facade` ran a 4M-pair 2-way join against a
     20 ms `statement_timeout`, which completed in < 20 ms under optimized `release-checked` builds.
4. **`pg-compat` nightly timeout & outdated transactional-DDL assertion (`scripts/verify-pg-compat.py`):**
   - `LivePostgres` spawned `postgres` with `stderr=subprocess.PIPE` without draining it; once
     cumulative error logs across `pg-regress` + `tlp-4way` + `isolation` + `pgwire` filled the
     64 KiB pipe buffer, PostgreSQL blocked indefinitely on `write(2)`, hitting the 20 min job
     timeout.
   - `independent-reader/*/mixed-ddl-*` still asserted the pre-`ADR-0060` `25001` rejection for
     `CREATE TABLE` inside `BEGIN`, whereas transactional DDL now succeeds (`fresh`) or raises
     `42P07` (`duplicate`) and rolls back atomically alongside prior DML on `ROLLBACK`.

## Outcome

- **`crates/rizzdb-core/src/like.rs`:** Verified `haystack[at] == first && haystack[at + last_off] == last` on every SWAR candidate hit in `find_bytes` (auditing all `has_zero_byte` call sites workspace-wide) and added `find_bytes_swar_borrow_false_positives_rejected` covering `[a, a^1, b]` and `[a, a^1, m, b]` across all 16 byte alignments.
- **`crates/rizzdb-txn/src/retention.rs`:** Guarded `self.reap_dropped_tables()` in `EngineInner::gc()` with `if !self.close.is_held_here()` so re-entrant GC calls defer `TaskHandle::stop()` until outside `CloseState::gate`.
- **`crates/rizzdb-core/src/types.rs` & `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`:** Returned `Error::InvalidParameterValue` (`SQLSTATE 22023`, matching PostgreSQL `hex_decode_safe`) for invalid `\x` hex bytea literals while keeping `Error::InvalidValue` (`22P02`) for escape-format errors, fixing the 2 remaining `pg-compat` PG 19 `pg_regress/expressions.sql` checks.
- **`crates/rizzdb-txn/src/txn/ddl.rs` & `crates/rizzdb-txn/src/open.rs`:** Preserved the `CatalogChange::Batch` wrapper for single-op transactional unique ordered index creation (`ADR-0060`) so `CatalogHistory` retains transactional provenance across both WAL replay and checkpoints without any wire-format change, and scoped `Engine::open`'s `staged_unique_building` restoration to transactional or FK-referenced unique builds so standalone online `create_ordered_index(..., unique = true)` (`ADR-0030`) stays non-blocking across crash recovery (`crash_loop::async_crash_loops_recover_a_prefix_*`). Added checkpoint-reopen and online-unique reopen assertions to `transactional_ddl.rs`.
- **`crates/rizzdb/tests/suite/facade_and_server.rs`:** Used a 15k-row zero-output non-equi `INNER JOIN ... ON a.id < b.id AND a.id > b.id` (evaluated inside `cross_join` before output allocation -> 0 output bytes) and 15k-row streaming `INNER JOIN ... ON a.k = b.k` (225M pairs, bounded memory) with a 100 ms `statement_timeout` so both debug and `release-checked` (including `RIZZDB_STORAGE=column`) reliably trigger `QueryCancelled` without hitting `MemoryBudgetExceeded`.
- **`scripts/verify-pg-compat.py`:** Redirected `LivePostgres` stderr to a temporary log file (`stderr.log`, matching `LiveRizzDB`) to eliminate the 64 KiB pipe deadlock, and updated `mixed-ddl` to assert `ADR-0060` transactional DDL rollback parity (`OK`/`42P07` + empty table + `42P01` after `ROLLBACK`).
- **Verification:** Confirmed all previously failing seeds/tests pass (`find_bytes_swar_borrow_false_positives_rejected`, `decimal_canonical_key_and_pg_bytea_parsing`, `wide_table_sql_differential_past_rank_and_chunk_boundaries` `seed=1367228566`, `transactional_ddl` 16/16, `async_crash_loops_recover_a_prefix_on_{reference,lsm}_storage`, `statement_timeout_and_metadata_truncate_through_facade` in debug + `release-checked` + `RIZZDB_STORAGE=column`, `scripts/check-scripts.py`, and full 5-suite `verify-pg-compat.py`).
