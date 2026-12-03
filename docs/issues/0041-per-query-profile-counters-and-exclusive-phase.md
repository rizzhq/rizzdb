---
id: ISS-0041
title: "Per-query profile: counters and exclusive phase times, span detail for slow queries, `EXPLAIN ANALYZE`"
status: done
depends: []
---

# ISS-0041 — Per-query profile: counters and exclusive phase times, span detail for slow queries, `EXPLAIN ANALYZE`

## Outcome

A query reports what it read and where its time went (`rizzdb::profile::capture`: counters and
exclusive phase times, thread-local, a load and a branch when off); `EXPLAIN ANALYZE` prints the
plans that ran with the profile; the demo shows it in its engine log and playground and exports
it on each operation's span (child spans per phase from 50 ms).

## Specs

Phases [67](../archive/phases/phase-67-query-profile.md)
