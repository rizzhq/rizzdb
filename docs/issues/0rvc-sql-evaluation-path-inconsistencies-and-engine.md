---
id: ISS-0rvc
title: "SQL evaluation-path inconsistencies and engine nits found by the 2026-12-09 review"
status: planned
priority: P1
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-0rvc — SQL evaluation-path inconsistencies and engine nits found by the 2026-12-09 review

## Goal

Smaller defects from [the review](../reviews/2026-12-09-fable.md) (findings D3, D4, E1 to E5, F1 to F6), to be split when taken.

- The vectorized path and the row interpreter disagree: `SUM` of a DECIMAL fails once the query
  has a scalar function; `ORDER BY` a column outside the select list is refused on the plain
  path; column-name case folding differs; `NATURAL JOIN` is parsed as an alias and a cross
  join; `SUBSTR(s, 0, n)`.
- Engine: transaction size is checked only inside the commit section; `DROP TABLE` reclaims
  nothing and is not atomic; the row cache's empty-cache fast path can leave a stale entry
  (from the code, not reproduced); `Database::close` returns `Ok` without closing while a
  connection is alive.
- Servers: unbounded `any_bucket` range in `rizzdb-events`; pgwire body reads without a
  deadline before authentication; three hand-written HTTP parsers without a line cap or
  `Transfer-Encoding` handling; the demo's unbounded unauthenticated writes and five routes
  that panic on a short path; CI actions pinned by tag.

When this closes: each item is fixed with a test, or split into its own issue, or dropped
with its reason.
