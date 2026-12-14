---
id: ISS-mqxj
title: "Inventory PostgreSQL behaviour differences in supported features against the reference PostgreSQL"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
---

# ISS-mqxj — Inventory PostgreSQL behaviour differences in supported features against the reference PostgreSQL

## Goal

The compatibility matrix lists features, not how supported ones behave differently from
PostgreSQL. Build the difference catalogue (MS-0034 criterion 1): run the reference PostgreSQL
next to RizzDB over the `pg_regress` corpus, the differential fuzzers and the audit probes in
`docs/reviews/`, and record each difference with a minimal statement and both results.
Known seeds: integer width typing (ISS-hn93), parameter inference and `::regclass` (ISS-yryk),
extended-protocol edge cases (ISS-neax), assignment casts, `LIMIT 1.5`, `-0.0` (ISS-vper),
NATURAL JOIN scoping (ISS-tvpm).

Done when the catalogue in `docs/postgresql-compatibility.md` covers every area named in the
MS-0034 exit criteria.
