---
id: ISS-sk2j
title: "Wait for ordered index readiness in sql.rs tests to eliminate CI flake"
status: done
priority: P2
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-sk2j — Wait for ordered index readiness in sql.rs tests to eliminate CI flake

## Goal

In CI run 48032630802, `rizzdb-query::sql json_path_operators_typed_extractors_cast_and_expr_group_by` flaked at `crates/rizzdb-query/tests/sql.rs:5755` (`row: TableColumnsScan products json_filters=[specs.processor:Text]` instead of `OrderedIndex idx_cat`). `CREATE INDEX` on ordered indexes runs `EngineInner::create_ordered_index_with_desc`, which registers an asynchronous background build; the test (and several sibling ordered-index tests in `sql.rs`) never called `wait_index_ready`, so under CI load `reader.index_readable` could still be `false` when `EXPLAIN ANALYZE` ran ~10 ms later.

## Outcome

- Added `wait_ordered_indexes_ready(&Engine, table)` helper to `crates/rizzdb-query/tests/sql.rs` that waits for every ordered index on a table to reach `IndexReady` via `Engine::wait_index_ready`.
- Called `wait_ordered_indexes_ready` after `CREATE INDEX` in `json_path_operators_typed_extractors_cast_and_expr_group_by` and 9 sibling ordered-index tests in `crates/rizzdb-query/tests/sql.rs` that previously omitted readiness waits.
- Verified with `cargo fmt --all --check`, `cargo clippy -p rizzdb-query --all-targets -- -D warnings`, `cargo xtask check-disallowed`, `scripts/records.py check`, and `cargo nextest run -p rizzdb-query --test sql`.

