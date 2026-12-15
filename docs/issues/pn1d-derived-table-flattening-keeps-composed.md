---
id: ISS-pn1d
title: "Derived-table flattening keeps composed expressions within the tree limits"
status: in-progress
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
---

# ISS-pn1d — Derived-table flattening keeps composed expressions within the tree limits

## Goal

Closeout audit `docs/reviews/2026-12-15-claude.md` D3-F1/F2. Flattening a derived table into
its outer statement substitutes each inner item into every outer reference with no bound:
six nested levels of `SELECT x + 1 + ... AS x` compose one expression ~1,200 high and the
server aborts on a stack overflow; 22 levels of `SELECT x + x AS x` grow the expression to
2^22 nodes (2.6 GB, outside the statement timeout and the memory budget). When it closes,
flattening applies only when every composed expression stays within `Limit::TreeDepth` and
adds a bounded number of nodes; otherwise the derived table is materialized.
