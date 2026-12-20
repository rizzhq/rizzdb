---
id: ISS-mqxj
title: "Inventory PostgreSQL behaviour differences in supported features against the reference PostgreSQL"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
closed: 2026-12-20
---

# ISS-mqxj — Inventory PostgreSQL behaviour differences in supported features against the reference PostgreSQL

## Goal

The compatibility matrix lists features, not how supported ones behave differently from
PostgreSQL. Build the difference catalogue (MS-0034 criterion 1): run the reference PostgreSQL
next to RizzDB over the `pg_regress` corpus, the differential fuzzers and the audit probes in
`docs/reviews/`, and record each difference with a minimal statement and both results.
Known seeds: integer width typing (ISS-hn93), parameter inference and `::regclass` (ISS-yryk),
extended-protocol edge cases (ISS-neax), assignment casts, `LIMIT 1.5`, `-0.0` (ISS-vper),
NATURAL JOIN scoping (ISS-tvpm).

Done when the catalogue in `docs/postgresql-compatibility.md` covers every area named in the
MS-0034 exit criteria.

## Outcome

Delivered the 8-area PostgreSQL 19 behavioural difference catalogue (`DIFF-01`–`DIFF-41`) in
[docs/postgresql-compatibility.md](../postgresql-compatibility.md#7-behavioural-difference-catalogue-supported-features-vs-postgresql-19)
by auditing all four protocol corpora live against pinned PostgreSQL 19.0
(`PostgreSQL 19.0 (Ubuntu 19.0-2.pgdg24.04+1)`) alongside `target/debug/rizzdb-server`:

1. **Corpus 1 (`tests/pg_regress/*.sql`, `tests/pg_isolation/*.spec`, `@skip[...]`):** Audited all
   32 `pg_regress` files, 8 `pg_isolation` specs, and 107 `@skip[...]` annotations; identified 4
   stale `@skip[...]` tags (transactional DDL, `FOR UPDATE` row locks, `NATURAL JOIN`,
   `json_build_object`) plus 1 stale ORM comment in `scripts/verify-orm-compat.py` (scale 6 vs. 16)
   for cleanup in `ISS-208r`.
2. **Corpus 2 (live `scripts/verify-pg-compat.py --expect-pg-major 19`):** Ran all 5 suites
   (`pg-regress` 2,848/0, `pgwire` 35/0, `isolation` 129/0, `tlp-4way` 330/0, `sqlsmith` 80/0;
   total **3,422 passed, 0 failed**) and audited deselected upstream SQLAlchemy tests in
   `scripts/verify-orm-compat.py`.
3. **Corpus 3 (`docs/reviews/` & 12 queued `MS-0034` issues):** Re-verified all queued issues live
   against PG 19 and current `rizzdb-server`, confirming that plain `EXPLAIN` on scalar-function
   `WHERE` / expression `GROUP BY` (`ISS-33jz`), valid `GROUP BY 1` ordinals (`ISS-07x4`, leaving
   only the `42601` vs. `42P10` SQLSTATE on out-of-range ordinals), and `COALESCE`/`GREATEST`/
   `NULLIF` parameter inference (`ISS-yryk`, leaving `UNION` and `::regclass`) already work on
   `rizzdb-exec`.
4. **Corpus 4 (135 targeted SQL & raw `pgwire` probes across all 8 areas):** Catalogued 41 concrete
   differences (`DIFF-01`–`DIFF-41`), including newly surfaced differences such as `pg_attribute.atttypid`
   returning `20` (`int8`) inconsistently with `information_schema.columns`, `CHAR(n)` trailing-space
   equality/`length`, `JSON` vs. `JSONB` canonicalization and `json = json`, `SELECT 0x10` parsing as
   `0 AS x10`, `ALTER TABLE ADD COLUMN ... NOT NULL` failing on empty tables with `42P16`, exact
   `Int64`/`Float64` comparison above $2^{53}$ (RizzDB more exact than PG 19), default expression
   column naming (`expr_N`), and `42601` vs. `42883`/`42P10` SQLSTATE mapping.

Gate: live PG 19.0 differential audit + `scripts/verify-pg-compat.py` (3,422/0) +
`scripts/records.py check`. No engine code changed in this issue; architectural `keep` vs. `close`
decisions and ADRs follow in `ISS-208r` and the remaining `MS-0034` issues.
