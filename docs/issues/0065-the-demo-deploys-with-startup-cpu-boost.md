---
id: ISS-0065
title: "The demo deploys with startup CPU boost"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
created: 2026-12-04
---

# ISS-0065 — The demo deploys with startup CPU boost

## Goal

- E2: after ISS-0063 and ISS-0064 only the "Laptops by CPU/RAM" preset misses deployed
  (4d3ca75: 334 ms median, 299-377), the request that a fresh instance answers first while its
  single vCPU also serves the start-up read-ahead threads and the background maintenance.
- When closed: the demo's Cloud Run service runs with startup CPU boost (a second vCPU during
  the start and for 10 s after), a deployment setting of the demo only.

## Behavior

- `deploy-demo.yml` deploys with `--cpu-boost`; the measurement's revisions inherit it.

## Tests

- None in code: the deployed E1/E2 measurement before and after.

## Outcome

Not adopted: measured deployed and reverted. E1/E2 with the boost (fcca613 deployed, run
47270957934) against without (4d3ca75, run 47268184745), medians of 3: Laptops preset 352
against 335 ms, stats preset 358 against 292, search by price descending 358 against 293, open
1.51 against 1.39 s. The CPU phases are unchanged; the first requests' time is their file reads
(the stats preset's 826 reads: 109-303 ms across starts), which a second vCPU does not shorten.
`--cpu-boost` is removed again from `deploy-demo.yml`.
