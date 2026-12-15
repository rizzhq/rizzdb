---
id: ISS-jcnp
title: "Prototype and ADR: bitmap index as segments versus inside data runs"
status: done
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
adrs: [ADR-0083]
closed: 2026-12-15
---

# ISS-jcnp — Prototype and ADR: bitmap index as segments versus inside data runs

## Goal

Bitmap indexes are fully resident and persisted as whole snapshots. Prototype both candidate designs of [target architecture](../target-architecture.md) section 5 on the bitmap index (separate manifest-registered segments, and an index stored inside each data run), measure facet counts and filtered scans against the current structure with `fts-probe` and the e-shop suite, and record the choice with the common segment lifecycle in an ADR.

## Outcome

Derived indexes are separate manifest-registered segments with signed deltas; no index data goes
into data runs (ADR-0083).

- **Prototype:** `experimental/rizzdb-bitmap-proto` answers the e-shop facet query, its filtered
  scan and `fts-probe`'s facet query from 1 to 64 immutable pieces, in memory and from files,
  checks every answer against the resident index, and runs on the bench host as suite
  `ms36-bitmap`.
- **Measurement** (run `ms36-bitmap-2`, [iss-jcnp-results.md](../experiments/iss-jcnp-results.md)):
  - one piece reads like the resident index on `fts-probe` (66 vs 66–68 µs);
  - pieces that readers must mask (all an in-run index can offer) cost 1.2–3.8× with two pieces
    and 4–52× with sixty-four;
  - deltas that name the rows that lost each value cost 1.06–1.09× with 1 % of the rows changed
    and 1.14–1.33× with 25 %;
  - merging pieces is cheaper than building one from rows (0.1–34 ms against 20–80 ms).
- **Risk carried to MS-0040:** its facet criterion (within 10 %) holds in the prototype only
  while deltas hold about 1 % of the rows. ADR-0083 sets the merge thresholds for that; the real
  delta and the snapshot recheck are not in the prototype.
- **Deviations from the plan:**
  - The first run (`ms36-bitmap-1`) had only masked pieces; the signed variant and a 1 % step
    were added after it and measured in a second run.
  - On the e-shop query the prototype's evaluator is 3.5× slower than the engine's on one piece,
    so piece counts are compared with the prototype's own one-piece figure.
  - `oltp-embedded`, `eshop-analytics` and `rizzdb-sqlbench` use no bitmap index and were not
    measured.
