---
id: IS-zx29
title: "Fix txn-core savepoint sequence rollback, overlay blob/read/write bounds, and exec-core agg metering & PreAggJoin P1s"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
