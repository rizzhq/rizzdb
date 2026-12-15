---
id: ISS-vtqh
title: "Resource oracle: SQL fuzzing under a hard allocator cap and deadline"
status: planned
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-15
---

# ISS-vtqh — Resource oracle: SQL fuzzing under a hard allocator cap and deadline

## Goal

Memory and cancellation bounds are checked by hand-written cases, and audits keep finding statements that exceed them. Add a fuzz oracle that runs generated statements (wide rows, deep and wide expressions, large inputs) against a server with a hard allocator cap at a fixed multiple of the query budget and a deadline; a crash, a cap overrun or a cancel later than the bound is a finding with a one-line reproduction.
