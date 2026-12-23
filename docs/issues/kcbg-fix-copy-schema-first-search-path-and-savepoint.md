---
id: ISS-kcbg
title: "Fix COPY schema-first search_path and savepoint-less Txn::delete own_keys atomicity"
status: done
priority: P1
milestone: MS-0044
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-kcbg — Fix COPY schema-first search_path and savepoint-less Txn::delete own_keys atomicity

## Goal

Remediate the 2 remaining P1 edge cases surfaced by the `MS-0044` post-fix verification re-audit:

1. **Schema-first `search_path` in `COPY` (`crates/rizzdb-server/src/copy.rs`):** `resolve_copy_table_id` walked `search_path` checking only `txn.table(&key)` and skipped views/sequences in earlier schemas, allowing `COPY x FROM STDIN` and `COPY x TO STDOUT` to silently target `public.x` when `s1.x` was a view shadowing it.
2. **Savepoint-less `Txn::delete` / `apply_row_delete` atomicity (`crates/rizzdb-txn/src/txn/write.rs`):** calling `remove_own_key` *after* `remove_write` / `insert_write` could leave `overlay` mutated while `own_keys` still held `(1, id)` if `remove_own_key` hit a key-spill `Error::Io` in a transaction without a savepoint, triggering an invariant panic on a subsequent `get_by_pk`.

## Outcome

- Replaced separate `resolve_copy_table_id`/`resolve_copy_view_exists` scans in `crates/rizzdb-server/src/copy.rs` with unified schema-first `resolve_copy_relation` across tables, views, and sequences, rejecting shadowed views/sequences in both `COPY FROM STDIN` and `COPY TO STDOUT`.
- Split `Txn::remove_own_key` in `crates/rizzdb-txn/src/txn/write.rs` into pure read-only `prepare_remove_own_key` + infallible `apply_remove_own_key` behind atomic `remove_write_and_own_key` and `insert_delete_and_remove_own_key` helpers (used across `txn/write.rs` and `txn/ddl.rs`) so all fallible spill reads run before any `overlay` or `own_keys` mutation.
- Added regression coverage in `crates/rizzdb-server/tests/suite/pgwire_extended.rs` (`COPY TO STDOUT` / `COPY FROM STDIN` view shadowing) and `crates/rizzdb-txn/tests/fast/chunked_txn.rs` (savepoint-less `Txn::delete` spill read fault followed by `get_by_pk`).
