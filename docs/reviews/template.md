---
date: YYYY-MM-DD
reviewer: reviewer-name
commit: 00000000
status: open               # open | triaged
scope: "short topic list"
---

# Independent Review — <Reviewer> (YYYY-MM-DD)

## Summary

Short verdict and overall readiness assessment. State the scope reviewed, what was executed
(local vs. live server, build profile, reference DB version), and what was not tested.

## Findings

| # | Severity | Area | Finding | Filed / Ref |
| --- | --- | --- | --- | --- |
| 1 | P0 / P1 / P2 | subsystem | One-line summary of the defect or gap | `ISS-XXXX` / — |

## Details

Evidence, root causes, and concrete scenarios for each finding above.

## Reproduction

Exact commands to reproduce from the repository root. Place self-contained reproducer scripts
(`*.py` / `*.sql`, never `*.sh`) and compact JSON/text outputs in
`docs/reviews/YYYY-MM-DD-<reviewer>/`.

```bash
# Exact reproduction commands here
```
