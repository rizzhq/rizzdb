---
id: ISS-218m
title: "Run pinned WideRows resource smoke check in pre-push and push CI"
status: done
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-17
closed: 2026-12-19
---

# ISS-218m — Run pinned WideRows resource smoke check in pre-push and push CI

## Goal

`rizzdb-bench::resource` (including the pinned `WideRows` cases that caught a 99.8 MiB wide-row
column-scan memory regression in `ISS-yerh`) only runs in `nightly.yml` (`storage-column` and
`lsm-tiny`). Catching a wide-row scan or allocator-cap regression currently requires a ~17-minute
hosted `nightly.yml` round-trip.

Add a fast (`< 5 s`) pinned `WideRows` / resource-oracle smoke check (covering both `Lsm` and
`Column` storage) to `scripts/check-closeout.py --pre-push` and push `.github/workflows/ci.yml`
without adding slow tests to `[profile.ci]`.

## Tests

- Running `scripts/check-closeout.py --pre-push` executes the pinned `WideRows` smoke check and
  passes in `< 5 s`.
- `scripts/tests/check_closeout_test.py` asserts parity between `scripts/check-closeout.py` and
  `.github/workflows/ci.yml` for the new smoke target.

## Outcome

Delivered as specified (local gates: `scripts/check-scripts.py` and
`scripts/check-closeout.py --pre-push` passing with `pinned_wide_rows_smoke` running in `~1.6 s`
in debug mode):

- `crates/rizzdb-bench/tests/resource/main.rs`: added `pinned_wide_rows_smoke` (exercising pinned
  `WideRows` cases `0..3` — full wide-row scan, filtered `LIKE` scan, and wide-row `DELETE` — on
  both `Row`/`Lsm` (`seed=0`) and `Column` (`seed=1`) storage over a 12 MiB wide-row table under a
  hard 9 MiB `CountingAlloc` cap, peaking at `~4.6 MiB` added heap in `~1.6 s`).
- `scripts/check-closeout.py` & `.github/workflows/ci.yml`: added `bench_resource_smoke_cmd()`
  (`cargo nextest run -p rizzdb-bench --test resource -E 'test(=pinned_wide_rows_smoke)' --profile
  ci --ignore-default-filter`) to `--pre-push` and push `ci.yml` without adding slow tests to
  `[profile.ci]`.
- `scripts/tests/check_closeout_test.py`: verified 1:1 parity between `check-closeout.py` and
  `ci.yml` for the new smoke target.

