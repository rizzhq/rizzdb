---
id: ISS-j9hy
title: "Independent project review by Astra"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-j9hy — Independent project review by Astra

## Goal

Publish an independent assessment of snapshot semantics, SQL plan equivalence, recovery and the evidence behind the e-shop benchmark. Include observed results and regression criteria.

## Outcome

Published the [Astra review](../reviews/2026-12-09-astra.md) for revision `a75d42d4`. Public-API and pgwire probes reproduced snapshot membership and score drift, a top-K projection error and incorrect empty-result type metadata. SQLite agreed on 192 ordered result comparisons before and after a process crash. The pre-push suite and five selected model, backup and recovery tests passed. The review gives a regression criterion for each SQL finding.
