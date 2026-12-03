---
id: ISS-0052
title: "A repeatable measurement of the demo by its milestone's protocol"
status: done
closed: 2026-12-03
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
  - **E1:** the open time of every start (the `DB ready (N ms)` figure), at least ten starts.
  - **E2:** each request as the first one on a fresh instance, three starts each, the median.
  - **E3:** each preset after one pass of the storefront and analytics requests, three
    readings, the median, divided by its E4 median.
  - **E4:** each request once to warm up, then five times, the median. The analytics page is
    reported without a target (E4 names storefront requests and presets).
  - **E5:** on a fresh instance, four bursts of Phase 64's 26 heavy requests at once; every
    answer is 200 or the 503 of the query-memory limit, the instance is the same before and
    after, and its peak RSS (`VmHWM`) is at most 480 MiB.
- **Fresh instances** (`--target`): `cloudrun` deploys a new revision of the service
  (`gcloud run services update --update-env-vars=RIZZDB_MEASURE_START=…`) and reads the new
  instance's open time from `/api/memory`; `local` starts the binary itself, after a page-cache drop
  (`--drop-caches`) and under 1 CPU and 512 MiB (`--limit`, `systemd-run --scope`); `url` makes
  none (E3–E5 only).
- **`GET /api/memory`** on the demo: `rss_bytes`, `peak_rss_bytes` (`VmRSS`, `VmHWM`), an
  `instance` id (process id and start time) and `open_ms` (the `DB ready` figure), without
  database work.
- **The deployed service's figures** (the criteria's): the workflow `deploy-demo.yml` started
  by hand with `measure` runs the protocol with `--target cloudrun` on a GitHub runner, under
  the deploy's identity and concurrency group, and uploads the readings as an artifact
  (`docs/deploy-demo-shop.md`). Amended 2026-12-03: the first plan, a bench VM suite
  `demo-deployed`, was a VM used only as an HTTP client; it took the baseline below and was
  then removed.
- **Bench VM suite** `demo-local` (`scripts/bench/gce_startup.py`, through the gateway): builds
  the demo from the commit, seeds 1M products on the local NVMe SSD and runs the protocol
  with `--target local --drop-caches --limit` (a development signal, not the criteria's
  figure). `RIZZDB_DEMO_ONLY` selects criteria.

## Tests

- `scripts/tests/demo_measure_test.py`: each criterion's verdict from readings (E1's count,
  median and maximum; E2's medians; E3's ratio and no verdict without a warm median; E4's
  targets by kind; E5's peak, refusals and restart), the comparison of two runs, and a run of
  E3–E5 against a fake demo (a refused `SELECT *` counts as answered).
- `scripts/tests/gce_startup_test.py`: the `demo-local` suite's commands (fixture cases added).
- `http_api::memory_endpoint_reports_rss_the_open_time_and_a_stable_instance_id`.

## Outcome

- Delivered as specified, with the deployed measurement moved from a bench VM suite to the
  `measure` mode of `deploy-demo.yml` (amended above).
- **Baseline of every criterion**, MS-0006's protocol, engine time (medians, ms), all five
  criteria missed. Deployed: run `iss52-deployed-1` (2026-12-03, the service at `0aee958`,
  1 vCPU / 512 MiB gen2, 1M products; open times from the service's log). VM: run
  `iss52-local-1` (the demo at `0aee958` on c3-standard-4-lssd under 1 CPU and 512 MiB, page
  cache dropped before each start), a development signal. Raw:
  `docs/experiments/raw/<run>/` (bucket `runs/<run>/`).

  | Criterion | Target | Deployed | VM |
  | --- | --- | --- | --- |
  | E1 open, 60 starts | median ≤ 3 s, max ≤ 6 s | 3,122 ms, max 7,880 ms | 998 ms |
  | E2 misses (first request) | ≤ 300 ms | wide-range 366, search-price-desc 345, analytics 378, preset stats 381, preset laptops 441 | wide-range 478, search-price-desc 546, search-page-3 454, preset stats 529, preset laptops 541 |
  | E3 misses (after other requests) | ≤ 1.3× warm | laptops 1.39×, top-cities 1.51× | laptops 1.68×, top-cities 3.23× |
  | E4 misses (warm) | storefront ≤ 40, presets ≤ 150 | category-filters 52, narrow-range 54, wide-range 90, search-price-desc 56, preset stats 151, preset laptops 178 | wide-range 48 |
  | E5 (4 bursts of 26) | no restart, peak ≤ 480 MiB | **killed for memory** in the 4th burst | met, peak 427.6 MiB, 51 of 104 refused |

  Analytics (no target): 408 ms warm deployed, 190 ms on the VM.
- **The VM is not the deployed service:** warm requests take about twice as long deployed
  (Cloud Run's vCPU against the c3's core), while cold first requests take longer on the VM
  (its page cache is dropped; the deployed instance's image files are not as cold). A VM
  reading is a direction, not a verdict; the criteria are read on the service.
- **Follow-up:** ISS-0053 (E5: the deployed instance is killed for memory under the burst).
  The other misses are the milestone's planned issues (ISS-0045 to ISS-0050).
- Amended 2026-12-03 after the close: the bench VM suite `demo-local` is removed (a VM's boot,
  toolchain, build and seed take tens of minutes, too slow for a quick check); the quick check
  is `--target local --drop-caches --cpus 1` in the session (`--cpus`: `taskset`, where there
  is no cgroup for `--limit`).
- Gate: `scripts/tests/demo_measure_test.py`, `scripts/tests/gce_startup_test.py`,
  `http_api` tests; the two runs above.
