---
id: ISS-25bb
title: "Larger-than-memory nightly oracle"
status: planned
priority: P1
milestone: MS-0041
depends: [ISS-eb22]
created: 2026-12-15
---

# ISS-25bb — Larger-than-memory nightly oracle

## Goal

No test or benchmark runs the engine on data larger than its memory budget. Add a nightly run with a 64 MiB budget over several GiB of table, bitmap, JSON and full-text data covering load, OLTP, search and analytics; it passes with no crash and a bounded peak resident size.
