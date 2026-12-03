---
id: ISS-0052
title: "A repeatable measurement of the demo by its milestone's protocol"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
created: 2026-12-03
---

# ISS-0052 — A repeatable measurement of the demo by its milestone's protocol

## Goal

MS-0006's exit criteria are measured by hand today (scratch scripts, one reading each), and
only for a few requests: the baselines of E2–E4 are incomplete and a later reading cannot be
compared with an earlier one. A script in the repository runs the milestone's protocol against
a deployed revision (cold start, first requests, after other requests, warm, load), prints one
table per criterion and writes the readings as JSON; the baseline of every criterion is
recorded here before another issue of the milestone changes code.

## Behavior

- **`scripts/demo-measure.py`** (standard library) runs MS-0006's protocol against a demo
  instance and prints one table per criterion with its verdict; `--out` writes every reading
  as JSON, `report FILE [--before FILE]` prints the tables again and compares two runs.
  - **Requests:** 14 storefront requests (categories, listings with and without a category,
    filters, a narrow and a wide price range, searches by relevance and by price both ways, a
    third search page, typeahead, a product, orders), the analytics page and the
    playground's five presets (`scripts/demo-measure.py list`). Requests that write (cart,
    checkout) are not measured. Engine time is the sum of the response's `queries[].ms`.
  - **E1:** the open time of every start (`DB ready (N ms)`), at least ten starts.
  - **E2:** each request as the first one on a fresh instance, three starts each, the median.
  - **E3:** each preset after one pass of the storefront and analytics requests, three
    readings, the median, divided by its E4 median.
  - **E4:** each request once to warm up, then five times, the median. The analytics page is
    reported without a target (E4 names storefront requests and presets).
  - **E5:** on a fresh instance, four bursts of Phase 64's 26 heavy requests at once; every
    answer is 200 or the 503 of the query-memory limit, the instance is the same before and
    after, and its peak RSS (`VmHWM`) is at most 480 MiB.
- **Fresh instances** (`--target`): `cloudrun` deploys a new revision of the service
  (`gcloud run services update --update-env-vars=RIZZDB_MEASURE_START=…`) and reads the open
  times from its log; `local` starts the binary itself, after a page-cache drop
  (`--drop-caches`) and under 1 CPU and 512 MiB (`--limit`, `systemd-run --scope`); `url` makes
  none (E3–E5 only).
- **`GET /api/memory`** on the demo: `rss_bytes`, `peak_rss_bytes` (`VmRSS`, `VmHWM`) and an
  `instance` id (process id and start time), without database work.
- **Bench VM suites** (`scripts/bench/gce_startup.py`, through the gateway, one VM): `demo-local`
  builds the demo from the commit, seeds 1M products on the local NVMe SSD and runs the
  protocol with `--target local --drop-caches --limit` (a development signal, not the
  criteria's figure); `demo-deployed` runs it against the deployed service with
  `--target cloudrun` (the criteria's figures). `RIZZDB_DEMO_ONLY` selects criteria.

## Tests

- `scripts/tests/demo_measure_test.py`: each criterion's verdict from readings (E1's count,
  median and maximum; E2's medians; E3's ratio and no verdict without a warm median; E4's
  targets by kind; E5's peak, refusals and restart), the comparison of two runs, and a run of
  E3–E5 against a fake demo (a refused `SELECT *` counts as answered).
- `scripts/tests/gce_startup_test.py`: the two suites' commands (fixture cases added).
- `http_api::memory_endpoint_reports_rss_and_a_stable_instance_id`.
