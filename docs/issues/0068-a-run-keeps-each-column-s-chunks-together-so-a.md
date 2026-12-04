---
id: ISS-0068
title: "A run keeps each column's chunks together, so a cold scan touches few file regions"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0067
created: 2026-12-04
---

# ISS-0068 — A run keeps each column's chunks together, so a cold scan touches few file regions

## Goal

A cold first request is slow on a disk where the first touch of a file region costs
milliseconds and a read inside a loaded region microseconds (ISS-0067's Cloud Run probe: 800
scattered small reads cost as much as reading every run file whole, 3.5 s; the same reads side
by side, 35 ms). The engine's first requests read little (1.9 MB in 826 reads) but from places
spread over a table's runs, because a row group holds every column: `file_read` is 310 to 350
ms of the 400 to 480. DuckDB, whose file keeps a column's blocks together, takes 160 to 330 ms.

When the issue closes, a run keeps each column's chunks together, so a scan of a few columns
touches a few regions of each run file, for every column table, and a cold first request's
`file_read` falls accordingly.

(Goal written on 2026-12-04 from ISS-0067's outcome, ISS-0069's triage session; the issue's
own session may refine it.)
