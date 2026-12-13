---
id: ISS-kfde
title: "Trim slow profile.ci tests to bring warm pre-push back under 75s budget"
status: done
priority: P2
milestone: MS-0030
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-kfde — Trim slow profile.ci tests to bring warm pre-push back under 75s budget

## Goal

Warm `scripts/check-closeout.py --pre-push` currently takes ~94 s against the target budget of
<= 75 s, with 18 tests in `[profile.ci]` exceeding 1.0 s (mostly `rizzdb-demo-shop::suite` and
`rizzdb::suite` tests taking 1.2–1.7 s each), slowing down every edit-verify-push cycle.

Trim oversized test fixtures, split combined tests, or move heavy stress/oracle checks to
`tests/diff` or `tests/slow` (per `docs/testing.md`) so zero `[profile.ci]` tests exceed 1.0 s
and warm `--pre-push` finishes in `<= 65 s` on a 2-vCPU cloud devbox.

## Behavior

- Replaced 250 ms polling sleeps in the demo-shop and embedded OTel HTTP retention threads
  (`crates/rizzdb-demo-shop/src/http.rs`, `experimental/rizzdb-otel/src/http.rs`) with a
  `(Mutex<bool>, Condvar)` `wait_timeout` so server shutdown wakes immediately.
- Compacted `Scale::Tiny` in `crates/rizzdb-demo-shop/src/seed.rs` to `(100, 48, 36)` (reviews
  capped at 60, product-event sessions floored at 36), merged redundant read-only admin HTTP tests
  sharing identical `Scale::Tiny` seeds, and replaced full `Scale::Tiny` seeding in auth/OTel
  tests with minimal 1-row fixtures.
- Made `[profile.ci]` in `.config/nextest.toml` strictly disjoint from `[profile.differentials]`
  by excluding `binary_id(rizzdb-txn::column_scan)` and `test(/::(diff|slow)::/)` (already run in
  `[profile.differentials]` and default `full`/`nightly`), and prefixed three exhaustive
  crash-at-every-operation loops (`lsm_storage.rs`, `recovery_v2.rs`) with `slow_`.
- Replaced real-disk `Default::default()` 64 MiB WAL preallocation with `DatabaseConfig::embedded()`
  or `Database::in_memory_with` in `rizzdb::suite` and `rizzdb-server::suite` tests that do not
  require full-size disk WALs, split `sql_compact_after_multiple_checkpoints_and_middle_update_preserves_manifest`
  into separate `_row` and `_column` tests, shortened wall-clock timeout waits in `pgwire` tests,
  and replaced multi-MiB SQL `INSERT ... VALUES` string-parsing loops with direct `Engine` inserts
  and post-insert index builds across `rizzdb-query::fast`, `rizzdb-txn::fast`, `rizzdb-log`,
  `rizzdb-index`, and `rizzdb-model`.
- Tightened the warm `--pre-push` budget in `scripts/check-closeout.py` from `75 s` to `65 s`,
  fixed `differentials_targets` to match `[profile.differentials]` only at line start (ignoring
  comments), and overlapped read-only `fmt` with `records check` + `xtask check-disallowed` in a
  2-lane static prefix.

## Tests

- `scripts/tests/check_closeout_test.py`: added `test_split_parallel_static_prefix_and_65s_pre_push_budget`.
- `scripts/check-scripts.py`: passed (`ruff`, `py_compile`, `bash -n`, all 21 Python test modules).
- `scripts/check-closeout.py --pre-push` (warm): `1532/1532` passed in `61.4 s` with `0` tests
  `>= 1.0 s` (CPU-slot `99.6 s`, max single test `0.921 s`).
- `cargo clippy --workspace --lib --bins -- -D warnings`: passed with zero warnings.

## Outcome

Warm `scripts/check-closeout.py --pre-push` on the 2-vCPU cloud devbox dropped from `83.6 s`
(`nextest (ci)` `70.6 s`, CPU-slot `124.6 s`, `13` tests `>= 1.0 s`) to **`61.4 s`**
(`nextest (ci)` `53.7 s`, CPU-slot `99.6 s`, **`0` tests `>= 1.0 s`**, max `0.921 s`), meeting
both the `<= 65 s` warm pre-push target and the zero-slow-test requirement.

