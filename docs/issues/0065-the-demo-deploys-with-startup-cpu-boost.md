---
id: ISS-0065
title: "The demo deploys with startup CPU boost"
status: in-progress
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
