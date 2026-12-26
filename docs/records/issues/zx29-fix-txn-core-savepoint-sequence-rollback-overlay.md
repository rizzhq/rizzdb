---
id: IS-zx29
title: "Fix txn-core savepoint sequence rollback, overlay blob/read/write bounds, and exec-core agg metering & PreAggJoin P1s"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-zx29 — Fix txn-core savepoint sequence rollback, overlay blob/read/write bounds, and exec-core agg metering & PreAggJoin P1s

## Goal

Fix all Round 4 independent blind BARS P1 findings in `txn-core` (4 P1) and `exec-core` (2 P1):

- **`txn-core` P1 #1:** Revert/clear `staged_seq_overrides` entries created or modified after a savepoint when `rollback_ddl_to` runs so rolled-back sequences do not persist as phantoms.
- **`txn-core` P1 #2:** Resolve out-of-row blobs on `predicate_columns` for uncommitted overlay rows in `Txn::index_range_filter_limit` before invoking `predicate`.
- **`txn-core` P1 #3:** Avoid unbounded untracked `had_own: BTreeSet<RowId>` materialization and poll `self.check_cancel()` in `Txn::update_rows_where` and `Txn::delete_rows_where`.
- **`txn-core` P1 #4:** Bound/meter own-write materialization (deferring blob resolution until emission where possible) and poll `self.check_cancel()` in `Txn::scan_range_chunks` and `Txn::key_read_unguarded`.
- **`exec-core` P1 #1:** Meter `Text`/`Bytes`/`Array` `MIN`/`MAX` payload bytes in `AggState::Extreme` and `Extremes::Generic` and include `ColumnVec::Array` key bytes in `Aggregator::new_group`.
- **`exec-core` P1 #2:** Restrict `PreAggJoin` Stage-1 aggregate expressions to infallible expressions when fact rows are aggregated before joining `dim`, and widen integer `SUM` Stage-1 outputs in Stage-2 re-aggregation (`s1_widen`) to prevent spurious intermediate `i64` overflow.

## References

- `refs/postgres/src/backend/commands/sequence.c`: savepoint-scoped transactional sequence rollback semantics.
- `refs/datafusion/datafusion/physical-plan/src/aggregates/group_values/mod.rs`: accounting variable-length group key and accumulator payload bytes against memory reservations.

## Outcome

Fixed all 6 Round 4 blind BARS P1 findings across `txn-core` and `exec-core`:

- **`txn-core` P1 #1:** Cleared post-savepoint `staged_seq_overrides` entries in `Txn::rollback_ddl_to` before restoring `mark.removed_seq_overrides`, and verified sequence existence in the effective catalog inside `Txn::sequence_def` so rolled-back sequences cannot persist as phantoms.
- **`txn-core` P1 #2:** Resolved out-of-row blobs on `predicate_columns` via `resolve_row_slots` for uncommitted overlay rows and added cooperative `check_cancel()` polling in `Txn::index_range_filter_limit`.
- **`txn-core` P1 #3:** Replaced unbounded `had_own: BTreeSet<RowId>` with spillable `IdSpillBuffer` + `has_write` checks and cooperative `check_cancel()` polling in `Txn::update_rows_where` and `Txn::delete_rows_where`.
- **`txn-core` P1 #4:** Added `ReadBudget` accounting, lazy per-chunk blob resolution, and `check_cancel()` polling for own-write overlays in `Txn::scan_range_chunks` and `Txn::key_read_unguarded`.
- **`exec-core` P1 #1:** Metered variable-length heap payload growth in `AggState::Extreme` and `Extremes::Generic` (`accumulate_whole` / `accumulate`), and accounted for `ColumnVec::Array` key payload bytes in `Aggregator::new_group`.
- **`exec-core` P1 #2:** Added `DataType::is_lossless_cast_to` and `Value::as_exact_i128` dispatch helpers in `rizzdb-core` (`ADR-0026`), gated `PreAggJoin` Stage-1 aggregate expressions to provably infallible expressions, and widened Stage-1 integer `SUM` outputs (`Decimal(38, 0)`) in both `reagg` (`Stage2Agg::SumWidenedInt` / `ReaggState::SumWidenedInt`) and PK-preserving `probe_dim_rows` (`narrow_int_sums`) so unmatched or merged FK groups never trigger spurious intermediate `i64` overflow.
- **Verification:** Added permanent regression tests `txn_core_r4_savepoint_seq_overlay_blob_and_bounds` and `exec_core_r4_extreme_array_metering_and_pre_agg_join_fixes`; full `scripts/check-closeout.py --pre-push` passed 21/21 (`xtask check-disallowed`, `xtask health --check`, nextest, `bench-smoke`, `pg-regress` 3,862/0, `pgwire` 35/0, SQLAlchemy/psycopg 433/0).

