---
id: ISS-vjd7
title: "rizzdb-experiment accepts and ignores flags a subcommand does not read"
status: planned
priority: P3
depends: []
created: 2026-12-15
---

# ISS-vjd7 — rizzdb-experiment accepts and ignores flags a subcommand does not read

## Goal

`rizzdb-experiment` reads flags lazily per subcommand and ignores any it does not read. The
MS-0029 and MS-0032 performance protocols passed `eshop-analytics --storage column --reps 7`,
and `eshop-analytics` reads neither (it always uses column storage and its own warm-run
count), so a protocol could state settings that never applied. When this closes, an unknown
flag for a subcommand is an error that names the flags the subcommand takes.
