---
id: ISS-218m
title: "Run pinned WideRows resource smoke check in pre-push and push CI"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-17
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
