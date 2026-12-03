---
id: ISS-0033
title: "Key-lookup join for a small side (primary-key point reads instead of a table scan)"
status: done
depends: [ISS-0003]
---

# ISS-0033 — Key-lookup join for a small side (primary-key point reads instead of a table scan)

## Outcome

A join of a small side (at most 1024 rows) with a table on its one-column primary key reads that
table by key instead of scanning it (analytics top-10 products: +169 → +10–37 MiB).

## Specs

Phases [60](../archive/phases/phase-60-key-lookup-join-for-small-sides.md)
