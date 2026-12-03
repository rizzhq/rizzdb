---
id: ISS-0029
title: "PK-clustered range-scan cache & large-memtable point-read bound"
status: planned
priority: P2
milestone: MS-0008
depends: [ISS-0004, ISS-0014]
split-from: ISS-0014
---

# ISS-0029 — PK-clustered range-scan cache & large-memtable point-read bound

## Goal

- Close the remaining ~54 µs vs. ~18 µs 100-row range-scan gap vs. SQLite (e.g. PK-clustered
  sorted cache); point-read memtable bound on large memtables.
