---
id: ISS-f3ft
title: "Synchronize backup_bench smoke test windows on commit events instead of wall time"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-f3ft — Synchronize backup_bench smoke test windows on commit events instead of wall time

## Goal

Nightly run `48301743046` (`full` job) failed in
`rizzdb-bench::slow experiments::backup_bench_restores_at_small_scale` at
`crates/rizzdb-bench/tests/slow/experiments.rs:56` (`with: WindowLine { length: 8.19ms, commits: 0 }`).
With `rows: 2_000` and `commit_rate: 200.0`, the two writer threads each sleep `10.0 ms` between
commits while all three backups finish in `~8.2 ms`, so under parallel CI load the backups window
can land entirely between writer ticks.

Replace the wall-clock assumption with event-driven commit synchronization (`Condvar`) for the
smoke test without altering real GCE CLI benchmark behavior.

## Outcome

- **`crates/rizzdb-bench/src/backup.rs`:** Added `warmup: Duration` and `min_window_commits: usize`
  to `BackupBenchOpts`, plus a `Condvar` notified whenever a writer records a commit sample:
  - When `min_window_commits > 0`, `backup_bench` waits for at least `min_window_commits` commits
    inside `[with, now)` before sealing the final backup (ensuring concurrent commits genuinely
    overlap the backup window and advance `backup_ts`), and waits for both `length` and at least
    `min_window_commits` commits inside `[without, now)` before stopping writers.
  - When `min_window_commits == 0` (CLI default in `crates/rizzdb-bench/src/main.rs`, with
    `warmup = 1 s`), CLI benchmark behavior and exact `with.length == without.length` semantics are
    unchanged.
- **`crates/rizzdb-bench/tests/slow/experiments.rs`:** Updated `backup_bench_restores_at_small_scale`
  to pass `warmup: Duration::ZERO` and `min_window_commits: 1` (and assert
  `report.without.length >= report.with.length`), eliminating the scheduler race and removing the
  1 s fixed warm-up sleep (~0.75 s per debug run).

### Verification
- `cargo nextest run -p rizzdb-bench --test slow backup_bench_restores_at_small_scale --stress-count 15`:
  15/15 passed.
- `cargo fmt --all --check`, `cargo clippy -p rizzdb-bench --all-targets -- -D warnings`,
  `cargo clippy -p rizzdb-bench --lib --bins -- -D warnings`,
  `RUSTDOCFLAGS="-D warnings" cargo doc -p rizzdb-bench --no-deps`,
  `cargo xtask check-disallowed`, and `scripts/records.py check` all pass locally.
- Hosted `CI`, `Deploy demo`, and fresh `Nightly` (`gh workflow run nightly.yml`) triggered on push.

