---
id: ISS-0052
title: "A repeatable measurement of the demo by its milestone's protocol"
status: planned
priority: P1
milestone: MS-0006
depends: []
created: 2026-12-03
---

# ISS-0052 — A repeatable measurement of the demo by its milestone's protocol

## Goal

MS-0006's exit criteria are measured by hand today (scratch scripts, one reading each), and
only for a few requests: the baselines of E2–E4 are incomplete and a later reading cannot be
compared with an earlier one. A script in the repository runs the milestone's protocol against
a deployed revision (cold start, first requests, after other requests, warm, load), prints one
table per criterion and writes the readings as JSON; the baseline of every criterion is
recorded here before another issue of the milestone changes code.
