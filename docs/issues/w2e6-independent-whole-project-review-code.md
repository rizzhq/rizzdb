---
id: ISS-w2e6
title: "Independent whole-project review (code, verification, process)"
status: done
priority: P1
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-w2e6 — Independent whole-project review (code, verification, process)

## Goal

The user asked for an independent evaluation of the whole project: what is solid, what is
defective, and how far the verification and the process can be trusted. When this closes, a
review by a fresh agent that read no earlier review is in `docs/reviews/`, its findings say
which were reproduced by execution and which come from reading the code, and each reproduced
defect has an issue.

## Outcome

Delivered: [docs/reviews/2026-12-09-fable.md](../reviews/2026-12-09-fable.md). Eight scoped
code reviews, fourteen findings reproduced by execution (against a local `rizzdb-server`
through `psql`, or by programs over `rizzdb::Database`; the programs are in the review's
appendix), the rest marked as read from the code only. No engine code was changed.

- **Gate the claims rest on:** local runs only. Fast tier (`--profile ci`): 1524 of 1524
  passed. Full default profile: 1,305 of 1,760 passed and none failed when the review was
  committed; the run was still in progress.
- **Follow-ups filed:** ISS-5w3w, ISS-ky3t, ISS-6gqb, ISS-fee0 (P0: data safety, liveness,
  resource bounds), ISS-zmzj, ISS-0rvc (P1). Four P0 issues at once is at the edge of "a
  handful": the user may lower or merge them.
- **For the user:** the review recommends disabling the direct `bulk_load` path and doing
  MS-0009 before the next feature milestone; both are the user's decisions.
- **Friction / suggestions:** two entries (session branch versus `main`; no SQL statement to
  force a flush).
