---
id: MS-0006
title: "The demo on Cloud Run is fast and robust"
status: active
created: 2026-12-03
---

# MS-0006 — The demo on Cloud Run is fast and robust

## Goal

The deployed demo (`demo.rizzdb.com`: Cloud Run, 1 vCPU / 512 MiB, scale to zero, 1M products)
is where RizzDB is seen. A visitor usually meets a fresh instance: the cold start, the first
requests after it, and requests that run after others have filled the caches. Each issue of this
milestone removes one cost the query profile (ISS-0041) shows there; at the end every request a
visitor makes answers fast on a fresh instance as well as on a warm one, and the instance stays
within its memory under concurrent heavy queries.

## Exit criteria

**Approved by the user on 2026-12-03.** Changing a criterion is the user's decision (`AGENTS.md`). Baselines are the deployed revision `e237267` (ISS-0044)
unless noted; ISS-0052 measures all of them by the protocol below before other code changes.

| # | Criterion | Target | Baseline |
| --- | --- | --- | --- |
| E1 | Cold start: the database opens (process start to ready) | median ≤ 3 s over 10 starts, every start ≤ 6 s | 4–5 s; one start in 40 took 16.6 s |
| E2 | First request after a start: engine time of each storefront request and playground preset | ≤ 300 ms each | "Laptops by CPU/RAM" 435 ms; first sorted pages 126–132 ms |
| E3 | After other requests (caches shared with them): each playground preset | ≤ 1.3 × its warm time | "Laptops by CPU/RAM" 231 ms against 125–152 ms (≈ 1.7 ×) |
| E4 | Warm: storefront requests and playground presets | storefront ≤ 40 ms, presets ≤ 150 ms (medians) | sorted pages 25–34 ms; "Laptops by CPU/RAM" 125–152 ms; the rest measured by ISS-0052 |
| E5 | Load: 26 concurrent heavy playground queries | peak RSS ≤ 480 MiB, every query answers or fails with the query-memory error, no restart | ≈ 470 MiB peak (Phase 64, locally with tuned malloc) |

## Protocol

- **Where:** the deployed revision, measured through the public HTTP API; engine time is the
  query profile's total (`queries[].profile` of the response, the span on Cloud Trace).
- **Fresh instance:** a new revision or an instance started after scale to zero; one reading of
  each first request per start, three starts, the median.
- **After other requests:** a fixed sequence of the other storefront and analytics requests,
  then the preset; three readings, the median.
- **Warm:** the same request five times in a row, the median of the last five after one
  warm-up.
- **Cold start:** the engine's open time from the instance log, ten starts.
- **Load:** the playground's heavy presets, 26 at once, peak RSS from the instance's memory
  metric.
- The script that runs this protocol is ISS-0052; its results go into each issue's outcome.

## Scope

In: the engine paths the demo's requests use (reads, facets, aggregates, scans, the cache,
open), the demo's configuration, and the robustness caps a long-running instance needs
(ISS-0043, ISS-0051). Out: new demo features, the UI, other deployments.

The demo shows where costs are; it is not what the engine is tuned for. Every engine change of
this milestone helps the class of workloads that has the cost, not the demo's requests alone
([development process, "Measurements"](../development-process.md#measurements)): no special
case for the demo's schema, data or queries, no default tuned to its instance. The demo's own
settings change in its configuration. A criterion only reachable by a demo-specific change is
reported as missed at the close.

## Outcome

Written at the milestone close: each criterion with its verdict and figure, what moved to a
later milestone. The close waits for the user.
