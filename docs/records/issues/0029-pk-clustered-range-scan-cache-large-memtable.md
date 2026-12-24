---
id: IS-0029
title: "PK-clustered range-scan cache & large-memtable point-read bound"
status: planned
priority: P3
depends: [IS-0004, IS-0014]
split-from: IS-0014
---

# IS-0029 — PK-clustered range-scan cache & large-memtable point-read bound

## Goal

- Close the remaining ~54 µs vs. ~18 µs 100-row range-scan gap vs. SQLite (e.g. PK-clustered
  sorted cache); point-read memtable bound on large memtables.
