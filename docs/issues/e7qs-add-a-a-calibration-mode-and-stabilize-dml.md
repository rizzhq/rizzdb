---
id: ISS-e7qs
title: "Add A/A calibration mode and stabilize dml_insert_row in bench-smoke.py"
status: done
priority: P2
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-e7qs — Add A/A calibration mode and stabilize dml_insert_row in bench-smoke.py

## Goal

In `bench.yml` (`ms40-close`), the A/A noise-calibration step (`ms40-aa`) exits 1 whenever a noisy
sync benchmark (`oltp/4a`) exceeds the 10% delta bar even though its sole purpose is saving
`--save-comparison` deltas for `ms40-ab --noise`. Separately, `dml/dml_insert_row` measures only
15 single-row `fdatasync` repeats (~0.12 ms each), causing 30–40% run-to-run NVMe jitter across
identical builds.

When this issue closes:
- `scripts/bench-smoke.py` supports `--calibrate-noise` (exits 0 after writing `--save-comparison`
  so A/A calibration steps never mark a bench run failed on noise alone), wired in
  `scripts/bench-gcp.py` / `bench.yml` and covered by unit tests.
- `crates/rizzdb-bench/suites/items/dml.json` increases sample stability for `dml_insert_row`
  without changing the operation's semantics.

## Outcome

- Added `--calibrate-noise` to `scripts/bench-smoke.py` (requires `--save-comparison` and a
  baseline via `--baseline-bin-dir` or `--compare`): writes the per-metric A/A deltas JSON,
  prints the full comparison report, still enforces metric/plan/row-digest parity (exiting 1 on
  any divergence), and exits 0 regardless of timing jitter.
- Wired `--calibrate-noise` into `engine-aa`, `ms39-aa`, and `ms40-aa` in
  `scripts/bench/gce_startup.py` and re-recorded `scripts/tests/fixtures/gce_startup_suites.json`.
- Raised `dml_insert_row` in `crates/rizzdb-bench/suites/items/dml.json` to its own
  `"warmups": 5, "repeats": 75` with 80 distinct single-row `INSERT` statements (`50001..50080`)
  for 5x better median stability without changing operation semantics.
- Added unit test `test_calibrate_noise_saves_deltas_and_exits_zero_despite_timing_jitter` and
  updated per-query repeat validation in `scripts/tests/bench_smoke_test.py`.
- Verified with `./scripts/check-scripts.py`, live end-to-end
  `python3 scripts/bench-smoke.py --scale quick --rounds 1 --calibrate-noise ...`, and
  `./scripts/check-closeout.py --pre-push` (all 14 steps passed).

