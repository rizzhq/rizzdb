---
id: ISS-jcnp
title: "Prototype and ADR: bitmap index as segments versus inside data runs"
status: in-progress
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
---

# ISS-jcnp — Prototype and ADR: bitmap index as segments versus inside data runs

## Goal

Bitmap indexes are fully resident and persisted as whole snapshots. Prototype both candidate designs of [target architecture](../target-architecture.md) section 5 on the bitmap index (separate manifest-registered segments, and an index stored inside each data run), measure facet counts and filtered scans against the current structure with `fts-probe` and the e-shop suite, and record the choice with the common segment lifecycle in an ADR.
