---
id: ISS-ysfa
title: "Out-of-row storage for large values"
status: planned
priority: P2
milestone: MS-0041
depends: []
created: 2026-12-15
---

# ISS-ysfa — Out-of-row storage for large values

## Goal

A row must fit one 16 MiB record and wide rows cause memory spikes in scans. Store values above a threshold out of row with a reference in the row, raising the value limit to 1 GiB.
