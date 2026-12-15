---
id: ISS-0brb
title: "Old-versus-new engine differential oracle"
status: planned
priority: P1
milestone: MS-0038
depends: []
created: 2026-12-15
---

# ISS-0brb — Old-versus-new engine differential oracle

## Goal

The new engine replaces the old one only when both return the same result for the same statement. Add a harness that runs the SLT corpora, the SQL differential generators and the PostgreSQL suites through both engines and reports any difference in rows, types or errors.
