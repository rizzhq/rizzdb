---
id: ISS-e7qs
title: "Add A/A calibration mode and stabilize dml_insert_row in bench-smoke.py"
status: planned
priority: P2
depends: []
created: 2026-12-18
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
